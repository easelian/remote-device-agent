//! Request-scoped MCP transport. One outstanding request per connection.
//! A timeout discards the entire connection; a tool call is never replayed.
use super::{Endpoint, Fault, Result};
use reqwest::{Client, Response, header::HeaderValue};
use serde_json::{Value, json};
use std::{
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const LIMIT: usize = 512 * 1024;
const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";

struct Pipes {
    child: Option<ManagedChild>,
    input: Option<ChildStdin>,
    replies: tokio::sync::mpsc::Receiver<Result<Value>>,
    reader: tokio::task::AbortHandle,
}

struct ManagedChild {
    child: Child,
    // The next launch waits until this child has actually exited.
    _lease: tokio::sync::OwnedMutexGuard<()>,
    _tracked: tokio::sync::watch::Receiver<()>,
}

impl ManagedChild {
    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        if let Some(pid) = self.child.id() {
            // process_group(0) creates a private group for this child.
            unsafe {
                libc::kill(-(pid as i32), signal);
            }
        }
    }
    fn kill(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        let _ = self.child.start_kill();
    }
    async fn exited(&mut self) -> bool {
        matches!(
            tokio::time::timeout(std::time::Duration::from_millis(400), self.child.wait()).await,
            Ok(Ok(_))
        )
    }
    async fn reap(mut self) {
        if self.exited().await {
            return;
        }
        #[cfg(unix)]
        {
            self.signal(libc::SIGTERM);
            if self.exited().await {
                return;
            }
        }
        self.kill();
        let _ = self.child.wait().await;
    }
}
impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.child.id().is_some() {
            self.kill()
        }
    }
}
impl Drop for Pipes {
    fn drop(&mut self) {
        // EOF is the normal stdio shutdown. Keep waits off the caller path.
        drop(self.input.take());
        self.reader.abort();
        if let Some(child) = self.child.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(child.reap());
        }
    }
}

enum Wire {
    Pipe(Box<Pipes>),
    Http {
        client: Client,
        url: String,
        session: Option<HeaderValue>,
    },
}

pub(super) struct Connection {
    wire: Wire,
    version: &'static str,
    sequence: u64,
    pub changed: Arc<AtomicBool>,
}

fn parse(raw: &[u8]) -> Result<Value> {
    serde_json::from_slice(raw).map_err(|_| Fault::PROTOCOL)
}

fn answer(value: Value, id: u64, changed: &AtomicBool) -> Result<Option<Value>> {
    if value["jsonrpc"] != "2.0" {
        return Err(Fault::PROTOCOL);
    }
    if value.get("id").is_none() && value["method"].is_string() {
        if value["method"] == "notifications/tools/list_changed" {
            changed.store(true, Ordering::Release)
        }
        return Ok(None);
    }
    if value["id"] != id
        || value.get("method").is_some()
        || value.get("result").is_some() == value.get("error").is_some()
    {
        return Err(Fault::PROTOCOL);
    }
    Ok(Some(value))
}

async fn http_reply(mut response: Response, id: u64, changed: &AtomicBool) -> Result<Value> {
    let sse = match response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
    {
        Some("application/json") => false,
        Some("text/event-stream") => true,
        _ => return Err(Fault::PROTOCOL),
    };
    let mut bytes = Vec::new();
    let mut line = 0;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Fault::IO)? {
        let start = bytes.len();
        if start + chunk.len() > LIMIT {
            return Err(Fault::LIMIT);
        }
        bytes.extend_from_slice(&chunk);
        if !sse {
            continue;
        }
        for i in start..bytes.len() {
            if bytes[i] != b'\n' {
                continue;
            }
            let raw = &bytes[line..i];
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            line = i + 1;
            if let Some(content) = raw.strip_prefix(b"data:") {
                data.extend_from_slice(content.strip_prefix(b" ").unwrap_or(content));
                data.push(b'\n');
            } else if raw.is_empty() && !data.is_empty() {
                if !data.iter().all(u8::is_ascii_whitespace)
                    && let Some(v) = answer(parse(&data)?, id, changed)?
                {
                    return Ok(v);
                }
                data.clear();
            }
        }
    }
    if sse {
        return Err(Fault::PROTOCOL);
    }
    answer(parse(&bytes)?, id, changed)?.ok_or(Fault::PROTOCOL)
}

// One bounded reader per live stdio session. It sleeps on the pipe while
// idle so notifications invalidate cached pages even between requests.
async fn read_pipe(
    stdout: ChildStdout,
    changed: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::Sender<Result<Value>>,
) {
    let mut output = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        let response = async {
            let mut remaining = LIMIT;
            for _ in 0..64 {
                line.clear();
                let n = (&mut output)
                    .take(remaining as u64)
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|_| Fault::IO)?;
                if n == 0 {
                    return Err(Fault::IO);
                }
                if !line.ends_with(b"\n") {
                    return Err(Fault::LIMIT);
                }
                remaining -= n;
                let v = parse(&line)?;
                if v.get("id").is_some() {
                    return Ok(v);
                }
                answer(v, 0, &changed)?;
            }
            Err(Fault::LIMIT)
        }
        .await;
        let failed = response.is_err();
        if tx.send(response).await.is_err() || failed {
            return;
        }
    }
}

impl Connection {
    pub(super) fn invalidated(&self) -> bool {
        self.changed.load(Ordering::Acquire)
    }
    pub(super) fn begin_refresh(&self) {
        self.changed.store(false, Ordering::Release)
    }
    pub(super) fn modern(&self) -> bool {
        self.version == MODERN
    }

    // Check only a managed child, immediately before reuse. Never repeat a
    // request if the process dies after dispatch.
    pub(super) fn exited(&mut self) -> bool {
        match &mut self.wire {
            Wire::Pipe(pipes) => {
                !matches!(pipes.child.as_mut().unwrap().child.try_wait(), Ok(None))
            }
            Wire::Http { .. } => false,
        }
    }

    async fn open(endpoint: &Endpoint) -> Result<Self> {
        let server = &endpoint.server;
        let changed = Arc::new(AtomicBool::new(false));
        let wire = if let Some(exe) = &server.command {
            let lease = endpoint.child_lock.clone().lock_owned().await;
            let mut cmd = Command::new(exe);
            cmd.args(&server.args)
                .env_clear()
                .kill_on_drop(true)
                .current_dir(std::path::Path::new(exe).parent().ok_or(Fault::DENIED)?)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(unix)]
            cmd.process_group(0)
                .env("PATH", "/usr/local/bin:/usr/bin:/bin");
            #[cfg(windows)]
            if let Some(root) = std::env::var_os("SystemRoot") {
                cmd.env("SystemRoot", root);
            }
            let mut child = cmd.spawn().map_err(|_| Fault::IO)?;
            let (tx, replies) = tokio::sync::mpsc::channel(1);
            let stdout = child.stdout.take().ok_or(Fault::IO)?;
            let reader = tokio::spawn(read_pipe(stdout, changed.clone(), tx)).abort_handle();
            Wire::Pipe(Box::new(Pipes {
                input: Some(child.stdin.take().ok_or(Fault::IO)?),
                replies,
                reader,
                child: Some(ManagedChild {
                    child,
                    _lease: lease,
                    _tracked: endpoint.events.children.subscribe(),
                }),
            }))
        } else {
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .pool_max_idle_per_host(1)
                .build()
                .map_err(|_| Fault::IO)?;
            Wire::Http {
                client,
                url: server.url.clone().ok_or(Fault::DENIED)?,
                session: None,
            }
        };
        Ok(Self {
            wire,
            version: MODERN,
            sequence: 0,
            changed,
        })
    }

    pub async fn connect(endpoint: &Endpoint) -> Result<Self> {
        let mut conn = Self::open(endpoint).await?;
        // Only discovery can fall back to a legacy handshake.
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            conn.exchange("server/discover", json!({}), false),
        )
        .await;
        match probe {
            Ok(Ok(v)) if v["result"]["capabilities"]["tools"].is_object() => return Ok(conn),
            Ok(Ok(v)) if v["error"].is_object() => {}
            Ok(Err(Fault::LEGACY_HTTP)) => {}
            Err(_) | Ok(Err(Fault::IO)) if matches!(conn.wire, Wire::Pipe(_)) => {
                drop(conn);
                conn = Self::open(endpoint).await?;
            }
            _ => return Err(Fault::PROTOCOL),
        }
        conn.version = LEGACY;
        let hello = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion":LEGACY, "capabilities":{},
                    "clientInfo":{"name":"rdh-agent","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if !hello["capabilities"]["tools"].is_object() {
            return Err(Fault::PROTOCOL);
        }
        conn.version = match hello["protocolVersion"].as_str() {
            Some(LEGACY) => LEGACY,
            Some("2025-06-18") => "2025-06-18",
            Some("2025-03-26") => "2025-03-26",
            Some("2024-11-05") if matches!(conn.wire, Wire::Pipe(_)) => "2024-11-05",
            _ => return Err(Fault::PROTOCOL),
        };
        conn.exchange("notifications/initialized", json!({}), true)
            .await?;
        Ok(conn)
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut response = self.exchange(method, params, false).await?;
        if !response["result"].is_object() {
            return Err(Fault::PROTOCOL);
        }
        let value = response["result"].take();
        if value.get("resultType").is_some_and(|t| t != "complete") {
            return Err(Fault::PROTOCOL);
        }
        Ok(value)
    }

    async fn exchange(
        &mut self,
        method: &str,
        mut params: Value,
        notification: bool,
    ) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        if self.version == MODERN {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion":MODERN,
                "io.modelcontextprotocol/clientInfo":{"name":"rdh-agent","version":env!("CARGO_PKG_VERSION")},
                "io.modelcontextprotocol/clientCapabilities":{}
            });
        }
        let mut message = json!({"jsonrpc":"2.0","method":method,"params":params});
        if !notification {
            message["id"] = json!(id);
        }
        match &mut self.wire {
            Wire::Pipe(p) => {
                let mut bytes = serde_json::to_vec(&message).map_err(|_| Fault::PROTOCOL)?;
                bytes.push(b'\n');
                p.input
                    .as_mut()
                    .unwrap()
                    .write_all(&bytes)
                    .await
                    .map_err(|_| Fault::IO)?;
                if notification {
                    return Ok(Value::Null);
                }
                let value = p.replies.recv().await.ok_or(Fault::IO)??;
                answer(value, id, &self.changed)?.ok_or(Fault::PROTOCOL)
            }
            Wire::Http {
                client,
                url,
                session,
            } => {
                let mut request = client
                    .post(url.as_str())
                    .header("accept", "application/json, text/event-stream")
                    .json(&message);
                if method != "initialize" {
                    request = request.header("mcp-protocol-version", self.version);
                }
                if self.version == MODERN {
                    request = request.header("mcp-method", method);
                    if let Some(name) = message["params"]["name"].as_str() {
                        request = request.header("mcp-name", name);
                    }
                }
                if let Some(key) = session.as_ref() {
                    request = request.header("mcp-session-id", key);
                }
                let response = request.send().await.map_err(|_| Fault::IO)?;
                if response.status().as_u16() == 400 && method == "server/discover" {
                    return Err(Fault::LEGACY_HTTP);
                }
                if !response.status().is_success() {
                    return Err(Fault::IO);
                }
                if method == "initialize" {
                    *session = response.headers().get("mcp-session-id").cloned();
                }
                if notification {
                    return Ok(Value::Null);
                }
                http_reply(response, id, &self.changed).await
            }
        }
    }
}
