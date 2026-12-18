//! Only explicit discovery, owner checks and authorized calls can open a session.
mod catalog;
mod config;
pub(crate) mod local;
mod permissions;
#[cfg(test)]
mod tests;
mod transport;

use catalog::Catalog;

use config::Server;
pub(crate) use config::Settings;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore, watch};
use transport::Connection;

pub(crate) const OPERATIONS: &[&str] = &["list_mcp_servers", "list_mcp_tools", "call_mcp_tool"];
const IDLE: Duration = Duration::from_secs(300);
const TTL: Duration = Duration::from_secs(60);
// Leave time for the response before the web gateway's 10 s deadline.
const CHECK_TIMEOUT: Duration = Duration::from_secs(7);
const MAX_CATALOG: usize = 512 * 1024;
const MAX_CALLS: usize = 8;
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
    const REVOKED: Self = Self::new(
        "policy_operation_denied",
        "Local MCP permissions changed during discovery",
    );
    const CHANGED: Self = Self::new(
        "operation_conflict",
        "Local MCP catalog changed. List tools again",
    );
    const SCHEMA: Self = Self::new(
        "invalid_arguments",
        "MCP input schema changed. List tools again before calling",
    );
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

struct Session {
    conn: Connection,
    catalog: Arc<Catalog>,
    validators: BTreeMap<String, jsonschema::Validator>,
    expires: Instant,
    used: tokio::time::Instant,
}

impl Session {
    async fn refresh(&mut self, endpoint: &Endpoint, grants: &permissions::Snapshot) -> Result<()> {
        self.conn.begin_refresh();
        let (catalog, expires) = catalog::fetch(&mut self.conn, endpoint, grants).await?;
        // Publish only after all pages have passed the same checks.
        if *self.catalog != catalog {
            self.catalog = Arc::new(catalog);
            self.validators.clear();
        }
        self.expires = expires;
        let mut view = endpoint.catalog.write().expect("MCP catalog");
        // A concurrent revocation removes this ticket before cancelling I/O.
        if view.loading.is_none() {
            return Err(Fault::REVOKED);
        }
        if self.conn.invalidated() {
            return Err(Fault::CHANGED);
        }
        *view = catalog::Discovery {
            tools: Some(self.catalog.clone()),
            expires: Some(expires),
            changed: self.conn.changed.clone(),
            ..catalog::Discovery::default()
        };
        endpoint.generation.fetch_add(1, Ordering::Release);
        drop(view);
        endpoint.published.notify_waiters();
        Ok(())
    }

    async fn execute(
        &mut self,
        name: &str,
        params: &Value,
        deadline: Instant,
        sent: &mut bool,
    ) -> Result<Value> {
        // Validators belong only to this live session. Never dispatch
        // against a cached discovery snapshot from a previous process.
        let validator = match self.validators.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Occupied(v) => v.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                let tool = self.catalog.get(name).ok_or(Fault::DENIED)?;
                v.insert(
                    jsonschema::validator_for(&tool["inputSchema"]).map_err(|_| Fault::PROTOCOL)?,
                )
            }
        };
        if !validator.is_valid(&params["arguments"]) {
            return Err(Fault::INVALID);
        }
        if Instant::now() >= deadline {
            return Err(Fault::TIMEOUT);
        }
        if self.conn.invalidated() {
            return Err(Fault::CHANGED);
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
    failures: u8,
    next_check: Option<Instant>,
    timer: Option<tokio::task::AbortHandle>,
}

impl State {
    fn disconnect(&mut self) {
        self.session = None;
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

#[derive(Clone)]
struct Events {
    children: watch::Sender<()>,
    binding: String,
}
impl Events {
    fn new(token: &str) -> Self {
        Self {
            children: watch::channel(()).0,
            binding: crate::config::sha256_hex(token.as_bytes()),
        }
    }
}

struct Endpoint {
    name: String,
    source: String,
    events: Events,
    child_lock: Arc<Mutex<()>>,
    calls: Semaphore,
    generation: AtomicU64,
    published: tokio::sync::Notify,
    server: Server,
    catalog: RwLock<catalog::Discovery>,
    state: Mutex<State>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.state.get_mut().disconnect();
    }
}

impl Endpoint {
    fn status(&self) -> &'static str {
        self.catalog.read().expect("MCP catalog").status()
    }

    fn checked(&self, grants: &permissions::Snapshot) -> Value {
        let view = self.catalog.read().expect("MCP catalog");
        let available: Vec<_> = view.tools.iter().flat_map(|t| t.keys()).collect();
        json!({"server":self.name,"revision":grants.revision,"available":available})
    }

    fn arm(self: &Arc<Self>, state: &mut State, mut stop: watch::Receiver<bool>) {
        if state.timer.is_some() {
            return;
        }
        let endpoint = Arc::downgrade(self);
        let mut until = tokio::time::Instant::now() + IDLE;
        let task = tokio::spawn(async move {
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
                state.timer = None;
                return;
            }
        });
        state.timer = Some(task.abort_handle());
    }
}

pub(crate) struct Manager {
    reloading: AtomicBool,
    events: Events,
    permissions: permissions::Permissions,
    endpoints: BTreeMap<String, Arc<Endpoint>>,
    stop: watch::Sender<bool>,
}

impl Manager {
    #[cfg(test)]
    fn new(settings: &Settings, config: Option<&Path>) -> crate::error::Result<Self> {
        Self::open(settings, config, Events::new(""))
    }

    fn open(
        settings: &Settings,
        config: Option<&Path>,
        events: Events,
    ) -> crate::error::Result<Self> {
        let mut manager = Self {
            reloading: AtomicBool::new(false),
            permissions: permissions::Permissions::load(config)?,
            events,
            endpoints: BTreeMap::new(),
            stop: watch::channel(false).0,
        };
        manager.install(settings);
        Ok(manager)
    }

    fn matches(&self, settings: &Settings) -> bool {
        self.endpoints.len() == settings.servers.len()
            && settings
                .servers
                .iter()
                .all(|(name, s)| self.endpoints.get(name).is_some_and(|e| e.server == *s))
    }

    fn reconfigure(&mut self, settings: &Settings) -> crate::error::Result<bool> {
        if self.matches(settings) {
            return Ok(false);
        }
        self.permissions.invalidate_revision()?;
        self.install(settings);
        Ok(true)
    }

    // The live configuration write lease excludes calls and discovery here.
    fn install(&mut self, settings: &Settings) {
        let mut old = std::mem::take(&mut self.endpoints);
        for (name, server) in &settings.servers {
            let previous = old.remove(name);
            if let Some(e) = &previous
                && e.server == *server
            {
                self.endpoints.insert(name.clone(), e.clone());
                continue;
            }
            let source = permissions::source(&self.events.binding, name, server);
            self.permissions.bind(name, &source);
            let endpoint = Endpoint {
                source,
                name: name.clone(),
                server: server.clone(),
                events: self.events.clone(),
                child_lock: previous
                    .as_ref()
                    .map(|e| e.child_lock.clone())
                    .unwrap_or_default(),
                calls: Semaphore::new(MAX_CALLS),
                generation: AtomicU64::new(0),
                published: tokio::sync::Notify::new(),
                catalog: RwLock::default(),
                state: Mutex::default(),
            };

            self.endpoints.insert(name.clone(), Arc::new(endpoint));
        }
    }

    pub fn close(&self) {
        self.stop.send_replace(true);
        for endpoint in self.endpoints.values() {
            if let Ok(mut state) = endpoint.state.try_lock() {
                state.disconnect();
            }
        }
    }
    pub async fn run(&self, op: &str, p: &Value, deadline: Instant) -> Result<Value> {
        if *self.stop.borrow() || self.reloading.load(Ordering::Acquire) {
            return Err(Fault::BUSY);
        }
        if Instant::now() >= deadline {
            return Err(Fault::TIMEOUT);
        }
        if op == "list_mcp_servers" {
            let permissions = self.permissions.current();
            let servers: Vec<_> = self
                .endpoints
                .iter()
                .filter(|(name, e)| permissions.exports(name, &e.server.allow_tools))
                .map(|(name, e)| json!({"name":name,"description":e.server.description,"catalog":e.status()}))
                .collect();
            return Ok(json!({"servers":servers}));
        }
        let name = p["server"].as_str().ok_or(Fault::INVALID)?;
        let endpoint = self.endpoints.get(name).ok_or(Fault::DENIED)?;
        let server = &endpoint.server;
        let tool = match op {
            "list_mcp_tools" | "check_mcp_export" => None,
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
        let checking = op == "check_mcp_export";
        let listing = op == "list_mcp_tools";
        let allowed = |grants: &permissions::Snapshot| {
            grants.exports(name, &server.allow_tools) && tool.is_none_or(|t| grants.allows(name, t))
        };
        let grants = self.permissions.current();
        if !allowed(&grants) {
            return Err(Fault::DENIED);
        }
        // Register before the cache read. The initializer may publish and
        // then keep the session lock for the duration of a long tool call.
        let published = endpoint.published.notified();
        let generation = endpoint.generation.load(Ordering::Acquire);
        if listing && let Some(page) = endpoint.page(p, &grants, false) {
            return Ok(page);
        }
        let _tracked = self.events.children.subscribe();
        // Bound queue length and charge any wait to the original deadline.
        let _demand = if checking {
            None
        } else {
            Some(endpoint.calls.try_acquire().map_err(|_| Fault::BUSY)?)
        };
        let deadline = if checking || listing {
            deadline.min(Instant::now() + CHECK_TIMEOUT)
        } else {
            deadline
        };
        let acquire = endpoint.state.lock();
        tokio::pin!(acquire);
        let mut state = tokio::select! {
            biased;
            _=tokio::time::sleep(deadline.saturating_duration_since(Instant::now()))=>return Err(Fault::TIMEOUT),
            _=published, if listing=>{
                let grants=self.permissions.current();
                if !allowed(&grants){return Err(Fault::DENIED)}
                if *self.stop.borrow() || self.reloading.load(Ordering::Acquire){return Err(Fault::BUSY)}
                if let Some(page)=endpoint.page(p,&grants,true){return Ok(page)}
                return Err(Fault::CHANGED)
            }
            guard=&mut acquire=>guard,
        };
        if *self.stop.borrow() || self.reloading.load(Ordering::Acquire) {
            return Err(Fault::BUSY);
        }
        if deadline <= Instant::now() {
            return Err(Fault::TIMEOUT);
        }
        // Revocation may have won the race while this request was queued.
        let permissions = self.permissions.current();
        if !allowed(&permissions) {
            return Err(Fault::DENIED);
        }
        let shared = endpoint.generation.load(Ordering::Acquire) != generation;
        if listing && let Some(page) = endpoint.page(p, &permissions, shared) {
            return Ok(page);
        }
        if checking {
            if p.as_object().is_none_or(|o| o.len() != 2) || !p["revision"].is_string() {
                return Err(Fault::INVALID);
            }
            if p["revision"] != permissions.revision {
                return Err(Fault::new("operation_conflict", "Refresh MCP permissions"));
            }
            if shared && endpoint.status() == "ready" {
                return Ok(endpoint.checked(&permissions));
            }
            if state.next_check.is_some_and(|next| next > Instant::now()) {
                return Err(Fault::BUSY);
            }
            state.next_check = Some(Instant::now() + Duration::from_secs(2));
        }
        if state.retry_at.is_some_and(|t| t > Instant::now()) {
            return Err(Fault::BUSY);
        }
        let mut sent = false;
        let mut stop = self.stop.subscribe();
        // Take the connection out while in use so cancellation cannot leave
        // an unmatched JSON-RPC response for the next call.
        let mut current = state.session.take();
        if current.as_mut().is_some_and(|s| s.conn.exited()) {
            current = None;
        }
        // Explicit owner checks alone never keep a new session alive.
        let warm = current.is_some();
        let refreshing = checking
            || listing
            || current
                .as_ref()
                .is_none_or(|s| s.conn.invalidated() || Instant::now() >= s.expires);
        let (previous, interrupt) = if refreshing {
            let mut view = endpoint.catalog.write().expect("MCP catalog");
            let signal = Arc::new(tokio::sync::Notify::new());
            view.loading = Some(signal.clone());
            (view.tools.clone(), Some(signal))
        } else {
            (None, None)
        };
        let request = async {
            if current.is_none() {
                current = Some(Session {
                    conn: Connection::connect(endpoint).await?,
                    catalog: Arc::default(),
                    validators: BTreeMap::new(),
                    expires: Instant::now(),
                    used: tokio::time::Instant::now(),
                });
            }
            let session = current.as_mut().unwrap();
            if refreshing {
                session.refresh(endpoint, &permissions).await?;
            }
            if listing {
                return endpoint.page(p, &permissions, true).ok_or(Fault::CHANGED);
            }
            if let Some(tool) = tool {
                if let Some(old) = previous.as_ref().and_then(|c| c.get(tool))
                    && let Some(new) = session.catalog.get(tool)
                    && old["inputSchema"] != new["inputSchema"]
                {
                    return Err(Fault::SCHEMA);
                }
                session.execute(tool, p, deadline, &mut sent).await
            } else {
                Ok(endpoint.checked(&permissions))
            }
        };
        let result = tokio::select! {
            biased;
            _=stop.wait_for(|v|*v)=>Err(Fault::BUSY),
            _=async {if let Some(signal)=interrupt {signal.notified().await}}, if refreshing=>Err(Fault::REVOKED),
            _ = tokio::time::sleep(deadline.saturating_duration_since(Instant::now())) => Err(Fault::TIMEOUT),
            result=request=>result,
        };
        if result.is_err() && (refreshing || sent) {
            let mut view = endpoint.catalog.write().expect("MCP catalog");
            if view.loading.take().is_some() || sent {
                view.failed = true;
            }
        }
        let healthy = matches!(
            result,
            Ok(_) | Err(Fault::INVALID | Fault::DENIED | Fault::SCHEMA | Fault::CHANGED)
        );
        if matches!(result, Err(Fault::REVOKED)) {
            state.disconnect();
            state.next_check = None;
        } else if healthy && !*self.stop.borrow() {
            state.failures = 0;
            state.retry_at = None;
            let keep_warm = !checking || warm || endpoint.calls.available_permits() < MAX_CALLS;
            if keep_warm && let Some(mut session) = current {
                if tool.is_some() || !warm {
                    session.used = tokio::time::Instant::now();
                }
                state.session = Some(session);
                endpoint.arm(&mut state, self.stop.subscribe());
            }
        } else {
            state.disconnect();
            state.failures = (state.failures + 1).min(6);
            state.retry_at =
                Some(Instant::now() + Duration::from_secs((1u64 << state.failures).min(60)));
        }
        result.map_err(|mut e| {
            if sent {
                e.state = "unknown";
            }
            e
        })
    }
}
