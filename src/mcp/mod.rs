//! Owner-approved local tools. A service has one serial connection, one lazy
//! catalog and one idle timer, independent of the Agent WebSocket generation.
mod config;
#[cfg(test)]
mod tests;
mod transport;

use config::Server;
pub(crate) use config::Settings;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, watch};
use transport::Connection;

pub(crate) const OPERATIONS: &[&str] = &["list_mcp_servers", "list_mcp_tools", "call_mcp_tool"];
const IDLE: Duration = Duration::from_secs(300);
const TTL: Duration = Duration::from_secs(60);
const MAX_CATALOG: usize = 512 * 1024;
const MAX_ARGS: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fault {
    pub code: &'static str,
    pub message: &'static str,
    pub state: &'static str,
}
type Result<T> = std::result::Result<T, Fault>;

impl Fault {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            state: "not_sent",
        }
    }
    const DENIED: Self = Self::new(
        "policy_operation_denied",
        "Local MCP service or tool is not permitted",
    );
    const INVALID: Self = Self::new("invalid_arguments", "Invalid local MCP arguments");
    const BUSY: Self = Self::new("operation_busy", "Local MCP service busy or cooling down");
    const IO: Self = Self::new("operation_unavailable", "Local MCP service unavailable");
    const PROTOCOL: Self = Self::new("agent_error", "Invalid local MCP response");
    const LIMIT: Self = Self::new("agent_error", "Local MCP response exceeded the limit");
    const TIMEOUT: Self = Self::new("operation_timeout", "Local MCP request timed out");
    const LEGACY_HTTP: Self = Self::new("agent_error", "Legacy MCP handshake required");
}

struct Tool {
    public: Value,
    validator: Option<jsonschema::Validator>,
}

struct Session {
    conn: Connection,
    tools: BTreeMap<String, Tool>,
    expires: Instant,
    used: tokio::time::Instant,
}

impl Session {
    async fn refresh(&mut self, server: &Server) -> Result<()> {
        if !self.conn.changed && Instant::now() < self.expires {
            return Ok(());
        }
        self.conn.changed = false;
        let mut tools = BTreeMap::new();
        let mut params = json!({});
        let mut total = 0;
        for _ in 0..16 {
            let mut result = self.conn.request("tools/list", params).await?;
            total += serde_json::to_vec(&result)
                .map_err(|_| Fault::PROTOCOL)?
                .len();
            if total > MAX_CATALOG {
                return Err(Fault::LIMIT);
            }
            for t in result["tools"].as_array_mut().ok_or(Fault::PROTOCOL)? {
                let name = t["name"].as_str().ok_or(Fault::PROTOCOL)?.to_owned();
                if !server.allow_tools.contains(&name) {
                    continue;
                }
                if tools.contains_key(&name) || !t["inputSchema"].is_object() {
                    return Err(Fault::PROTOCOL);
                }
                let mut public = json!({"name":name,"inputSchema":t["inputSchema"].take()});
                if let Some(description) = t["description"].as_str() {
                    public["description"] = description.into();
                }
                tools.insert(
                    name,
                    Tool {
                        public,
                        validator: None,
                    },
                );
            }
            if result["nextCursor"].is_null() {
                self.tools = tools;
                self.expires = Instant::now() + TTL;
                return Ok(());
            }
            let cursor = result["nextCursor"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 4096)
                .ok_or(Fault::PROTOCOL)?;
            params = json!({"cursor":cursor});
        }
        Err(Fault::LIMIT)
    }

    async fn execute(
        &mut self,
        server: &Server,
        params: &Value,
        tool: Option<&str>,
        deadline: Instant,
        sent: &mut bool,
    ) -> Result<Value> {
        self.refresh(server).await?;
        let Some(name) = tool else {
            let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
            let offset = params["offset"].as_u64().unwrap_or(0).min(256) as usize;
            let items: Vec<_> = self
                .tools
                .values()
                .skip(offset)
                .take(limit)
                .map(|t| &t.public)
                .collect();
            let next = offset + items.len();
            return Ok(
                json!({"tools":items,"next_offset":(next<self.tools.len()).then_some(next)}),
            );
        };
        let entry = self.tools.get_mut(name).ok_or(Fault::DENIED)?;
        // The validator has no HTTP/file resolution features. Compile only
        // on first use, on the RPC blocking thread, never on a socket worker.
        if entry.validator.is_none() {
            entry.validator = Some(
                jsonschema::validator_for(&entry.public["inputSchema"])
                    .map_err(|_| Fault::PROTOCOL)?,
            );
        }
        if !entry
            .validator
            .as_ref()
            .is_some_and(|v| v.is_valid(&params["arguments"]))
        {
            return Err(Fault::INVALID);
        }
        if Instant::now() >= deadline {
            return Err(Fault::TIMEOUT);
        }
        *sent = true;
        let mut result = self
            .conn
            .request(
                "tools/call",
                json!({"name":name,"arguments":params["arguments"]}),
            )
            .await?;
        if !result["content"].is_array() || result.get("isError").is_some_and(|v| !v.is_boolean()) {
            return Err(Fault::PROTOCOL);
        }
        // Keep the upstream result nested. Never let it supply Hub metadata.
        result
            .as_object_mut()
            .unwrap()
            .retain(|k, _| matches!(k.as_str(), "content" | "structuredContent" | "isError"));
        Ok(json!({"result":result}))
    }
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    retry_at: Option<Instant>,
    timer: bool,
}

struct Endpoint {
    server: Server,
    state: Mutex<State>,
}

impl Endpoint {
    fn arm(self: &Arc<Self>, state: &mut State, mut stop: watch::Receiver<bool>) {
        if state.timer {
            return;
        }
        state.timer = true;
        let endpoint = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut until = tokio::time::Instant::now() + IDLE;
            loop {
                tokio::select! {
                    _=tokio::time::sleep_until(until)=>{},
                    _=stop.wait_for(|v|*v)=>{},
                }
                let Some(endpoint) = endpoint.upgrade() else {
                    return;
                };
                let mut state = endpoint.state.lock().await;
                if !*stop.borrow()
                    && let Some(session) = &state.session
                {
                    until = session.used + IDLE;
                    if until > tokio::time::Instant::now() {
                        continue;
                    }
                }
                state.session = None;
                state.timer = false;
                return;
            }
        });
    }
}

pub(crate) struct Manager {
    endpoints: BTreeMap<String, Arc<Endpoint>>,
    stop: watch::Sender<bool>,
}

impl Manager {
    pub fn new(settings: &Settings) -> Self {
        let endpoints = settings
            .servers
            .iter()
            .map(|(name, server)| {
                (
                    name.clone(),
                    Arc::new(Endpoint {
                        server: server.clone(),
                        state: Mutex::default(),
                    }),
                )
            })
            .collect();
        Self {
            endpoints,
            stop: watch::channel(false).0,
        }
    }
    pub fn close(&self) {
        self.stop.send_replace(true);
        for endpoint in self.endpoints.values() {
            if let Ok(mut state) = endpoint.state.try_lock() {
                state.session = None;
            }
        }
    }
    pub async fn run(&self, op: &str, p: &Value, deadline: Instant) -> Result<Value> {
        if *self.stop.borrow() {
            return Err(Fault::BUSY);
        }
        if op == "list_mcp_servers" {
            let servers: Vec<_> = self
                .endpoints
                .iter()
                .map(|(name, e)| json!({"name":name,"description":e.server.description}))
                .collect();
            return Ok(json!({"servers":servers}));
        }
        let endpoint = self
            .endpoints
            .get(p["server"].as_str().ok_or(Fault::INVALID)?)
            .ok_or(Fault::DENIED)?;
        let server = &endpoint.server;
        let tool = match op {
            "list_mcp_tools" => None,
            "call_mcp_tool" => {
                let name = p["tool"].as_str().ok_or(Fault::INVALID)?;
                if !server.allow_tools.contains(name) {
                    return Err(Fault::DENIED);
                }
                if !p["arguments"].is_object()
                    || serde_json::to_vec(&p["arguments"])
                        .map_err(|_| Fault::INVALID)?
                        .len()
                        > MAX_ARGS
                {
                    return Err(Fault::INVALID);
                }
                Some(name)
            }
            _ => return Err(Fault::DENIED),
        };
        let mut state = endpoint.state.try_lock().map_err(|_| Fault::BUSY)?;
        if state.retry_at.is_some_and(|t| t > Instant::now()) {
            return Err(Fault::BUSY);
        }
        if deadline <= Instant::now() {
            return Err(Fault::TIMEOUT);
        }
        let mut sent = false;
        let mut stop = self.stop.subscribe();
        // Take the connection out while in use so cancellation cannot leave
        // an unmatched JSON-RPC response for the next call.
        let mut current = state.session.take();
        let request = async {
            if current.is_none() {
                current = Some(Session {
                    conn: Connection::connect(server).await?,
                    tools: BTreeMap::new(),
                    expires: Instant::now(),
                    used: tokio::time::Instant::now(),
                });
            }
            current
                .as_mut()
                .unwrap()
                .execute(server, p, tool, deadline, &mut sent)
                .await
        };
        let result = tokio::select! {
            biased;
            _=stop.wait_for(|v|*v)=>Err(Fault::BUSY),
            _ = tokio::time::sleep(deadline.saturating_duration_since(Instant::now())) => Err(Fault::TIMEOUT),
            result=request=>result,
        };
        if matches!(result, Ok(_) | Err(Fault::INVALID | Fault::DENIED)) && !*self.stop.borrow() {
            if let Some(mut session) = current {
                session.used = tokio::time::Instant::now();
                state.session = Some(session);
                endpoint.arm(&mut state, self.stop.subscribe());
            }
        } else {
            state.retry_at = Some(Instant::now() + Duration::from_secs(2));
        }
        result.map_err(|mut e| {
            if sent {
                e.state = "unknown";
            }
            e
        })
    }
}
