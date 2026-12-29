//! Admission and execution live longer than any particular WebSocket session.
mod access;
mod activity;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::audit::{AuditLog, AuditRecord};
use crate::browser::{Browsers, OPERATIONS as BROWSER_OPERATIONS, Principal};
use crate::config::{DeviceConfig, sha256_hex};
use crate::error::{Error, Result};
use crate::files::{
    FILE_EXISTS, FILE_HASH_CONFLICT, FILE_OPERATIONS, Files, MUTATION_DEADLINE_EXPIRED,
    MUTATION_SHUTTING_DOWN,
};
use crate::policy::Policy;
use crate::processes::{ExitHook, PROCESS_OPERATIONS, Processes};
use crate::receipts::{Begin, ReceiptError, Receipts, result_summary};
use crate::sandbox::Sandbox;
use crate::searches::{SEARCH_OPERATIONS, SHUTTING_DOWN, START_EXPIRED, Searches};
use crate::startup::{Mode, STARTUP_OPERATIONS, Startup};
use crate::system;
use crate::transport::{MAX_FRAME, MAX_QUEUED_BYTES, Sender};

const ORDINARY_LIMIT: usize = 8;
const RESPONSE_DEADLINE: Duration = Duration::from_secs(20);
const RESPONSE_SEND_DEADLINE: Duration = Duration::from_secs(5);
const RECEIPT_ACK_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(6);
const OFFLINE_GRACE: Duration = Duration::from_secs(300);
const NULL: Value = Value::Null;

#[derive(Clone)]
struct Failure {
    code: String,
    message: String,
    state: &'static str,
    summary: Value,
}

impl Failure {
    fn new(code: impl Into<String>, message: impl Into<String>, state: &'static str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            state,
            summary: json!({}),
        }
    }
    fn receipt(error: ReceiptError) -> Self {
        Self {
            code: error.code.into(),
            message: error.message.into(),
            state: error.state,
            summary: error.summary,
        }
    }
}

enum Outcome {
    Success(Value),
    Failure(Failure),
}

struct Request {
    id: String,
    operation: String,
    params: Value,
    deadline: Instant,
    receipt_id: Option<String>,
    browser_principal: Option<Principal>,
    owner: bool,
}

pub type ActiveIds = Arc<Mutex<HashSet<String>>>;

#[derive(Debug)]
pub struct InvalidRequest;

struct Flight {
    runtime: Arc<Runtime>,
    id: String,
    active_ids: ActiveIds,
    permit: Option<OwnedSemaphorePermit>,
}

struct DiagnosticFlight {
    runtime: Arc<Runtime>,
    permit: Option<OwnedSemaphorePermit>,
}

struct ResponseFlight(Arc<Runtime>);
impl Drop for ResponseFlight {
    fn drop(&mut self) {
        self.0.responses.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
#[derive(Default)]
struct CompletionGate {
    entered: Notify,
    released: Mutex<bool>,
    wake: std::sync::Condvar,
}

#[cfg(test)]
impl CompletionGate {
    fn wait(&self) {
        let released = self.released.lock().unwrap();
        self.entered.notify_one();
        let (released, timeout) = self
            .wake
            .wait_timeout_while(released, Duration::from_secs(30), |released| !*released)
            .unwrap();
        assert!(
            *released && !timeout.timed_out(),
            "completion gate timed out"
        );
    }

    #[cfg(any(
        target_os = "linux",
        all(
            target_os = "macos",
            feature = "experimental-macos-files",
            feature = "experimental-macos-processes",
            feature = "experimental-macos-audit"
        )
    ))]
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

impl Drop for DiagnosticFlight {
    fn drop(&mut self) {
        // Shutdown observes active == 0 as completion. Return capacity first.
        drop(self.permit.take());
        self.runtime.active.fetch_sub(1, Ordering::AcqRel);
        self.runtime.finished.notify_one();
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Ok(mut ids) = self.active_ids.lock() {
            ids.remove(&self.id);
        }
        // Shutdown observes active == 0 as completion. Return capacity first.
        drop(self.permit.take());
        self.runtime.active.fetch_sub(1, Ordering::AcqRel);
        self.runtime.finished.notify_one();
    }
}

struct Connection {
    generation: u64,
    sender: Sender,
    // Cluster ready publishes the receipt sender before active restores online work.
    online: bool,
}

pub struct Runtime {
    activity: Option<Arc<activity::Console>>,
    config: DeviceConfig,
    access: access::Access,
    pub(crate) access_changed: tokio::sync::watch::Sender<bool>,
    policy: Policy,
    files: Arc<Files>,
    searches: Arc<Searches>,
    processes: Arc<Processes>,
    sandbox: Arc<Sandbox>,
    startup: Option<Arc<Startup>>,
    audit: Option<Arc<AuditLog>>,
    pub receipts: Receipts,
    browsers: Arc<Browsers>,
    pub(crate) mcp: crate::mcp::local::Live,
    browser_work: Arc<Semaphore>,
    browser_control: Arc<Semaphore>,
    mcp_control: Arc<Semaphore>,
    ordinary: Arc<Semaphore>,
    receipt_ack_timers: Arc<Semaphore>,
    status: Arc<Semaphore>,
    diagnostic_audit: Arc<Semaphore>,
    closing: AtomicBool,
    active: AtomicUsize,
    responses: AtomicUsize,
    finished: Notify,
    generation: AtomicU64,
    offline_epoch: AtomicU64,
    connection: Mutex<Option<Connection>>,
    control_fence: Mutex<crate::cluster::Fence>,
    #[cfg(test)]
    completion_gate: Mutex<Option<Arc<CompletionGate>>>,
    #[cfg(test)]
    connection_gate: Mutex<Option<Arc<CompletionGate>>>,
}

impl Runtime {
    pub fn new(
        config: DeviceConfig,
        policy: Policy,
        audit: Option<Arc<AuditLog>>,
    ) -> Result<Arc<Self>> {
        Self::with_startup(config, policy, audit, None)
    }

    pub fn with_startup(
        config: DeviceConfig,
        policy: Policy,
        audit: Option<Arc<AuditLog>>,
        startup: Option<Arc<Startup>>,
    ) -> Result<Arc<Self>> {
        Self::with_config_path(config, policy, audit, startup, None)
    }

    pub fn with_config_path(
        config: DeviceConfig,
        policy: Policy,
        audit: Option<Arc<AuditLog>>,
        startup: Option<Arc<Startup>>,
        config_path: Option<&std::path::Path>,
    ) -> Result<Arc<Self>> {
        let files =
            Arc::new(Files::new(&config.roots, config.allow_write).map_err(Error::message)?);
        // Check after pinning the roots, before any operation (including either
        // search backend) can use the handles. The file service revalidates its
        // pinned root identity when opening paths.
        crate::private_roots::check(&config.roots, config_path)?;
        let searches = Searches::new(Arc::clone(&files));
        let sandbox = Arc::new(Sandbox::prepare(&config, &policy, config_path)?);
        let activity = activity::Console::open();
        let exit_hook: Option<ExitHook> = (audit.is_some() || activity.is_some()).then(|| {
            let console = activity.clone();
            let audit = audit.clone();
            Arc::new(move |id: String, mut result: Value| {
                let elapsed = result
                    .as_object_mut()
                    .and_then(|m| m.remove("elapsed_us"))
                    .and_then(|v| v.as_u64())
                    .map(Duration::from_micros)
                    .unwrap_or_default();
                if let Some(console) = &console {
                    console.process_exit(&result, elapsed);
                }
                let Some(audit) = &audit else {
                    return;
                };
                let started_ms = result
                    .get("started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    * 1000.0;
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
                    * 1000.0;
                let duration_ms = (now_ms - started_ms).max(0.0).min(u64::MAX as f64) as u64;
                let status = result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let error = result
                    .get("error")
                    .filter(|value| !value.is_null())
                    .map(Value::to_string);
                if audit
                    .record(AuditRecord {
                        id: Some(id),
                        operation: "process_exit".into(),
                        status,
                        duration_ms,
                        params: json!({}),
                        result: Some(result),
                        error,
                    })
                    .is_err()
                {
                    eprintln!(
                        "Local audit could not record process completion; inspect audit health"
                    );
                }
            }) as ExitHook
        });
        let processes = Arc::new(
            Processes::with_sandbox(
                &config,
                Arc::clone(&files),
                policy.inherit_env.clone(),
                exit_hook,
                Arc::clone(&sandbox),
            )
            .map_err(Error::message)?,
        );
        // Browser sessions are offered beside a shell only as the owner decided.
        let shell = crate::browser::Shell {
            enabled: !PROCESS_OPERATIONS.is_empty()
                && policy
                    .effective_operations(&["start_process"], &config)
                    .iter()
                    .any(|operation| operation == "start_process"),
            sandboxed: sandbox.is_isolated(),
        };
        let browsers = Arc::new(Browsers::new(
            &policy.browser,
            config_path,
            &config.token,
            shell,
        ));
        let mut receipts = Receipts::new(&config.token)?;
        receipts.sequence_path = config_path.map(|p| p.with_extension("sequence"));
        Ok(Arc::new(Self {
            activity,
            access_changed: tokio::sync::watch::channel(false).0,
            access: access::Access::new(&config, config_path)?,
            mcp: crate::mcp::local::Live::new(&policy, config_path, &config.token)?,
            config,
            policy,
            files,
            searches,
            processes,
            sandbox,
            startup,
            audit,
            receipts,
            browsers,
            browser_work: Arc::new(Semaphore::new(2)),
            browser_control: Arc::new(Semaphore::new(1)),
            mcp_control: Arc::new(Semaphore::new(2)),
            ordinary: Arc::new(Semaphore::new(ORDINARY_LIMIT)),
            receipt_ack_timers: Arc::new(Semaphore::new(ORDINARY_LIMIT)),
            status: Arc::new(Semaphore::new(1)),
            diagnostic_audit: Arc::new(Semaphore::new(1)),
            closing: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            responses: AtomicUsize::new(0),
            finished: Notify::new(),
            generation: AtomicU64::new(0),
            offline_epoch: AtomicU64::new(0),
            connection: Mutex::new(None),
            control_fence: Mutex::new(crate::cluster::Fence::default()),
            #[cfg(test)]
            completion_gate: Mutex::new(None),
            #[cfg(test)]
            connection_gate: Mutex::new(None),
        }))
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn bind(&self, generation: u64, sender: Sender) -> bool {
        let Ok(fence) = self.control_fence.lock() else {
            return false;
        };
        if fence.highest.is_some() {
            return false;
        }
        let Ok(mut connection) = self.connection.lock() else {
            return false;
        };
        self.mark_online();
        *connection = Some(Connection {
            generation,
            sender,
            online: true,
        });
        true
    }

    // Online/offline transitions and expiry are serialized by the connection lock.
    fn mark_online(&self) {
        self.offline_epoch.fetch_add(1, Ordering::AcqRel);
        self.processes.mark_online();
        self.browsers.mark_online();
    }

    pub fn last_cluster_identity(&self) -> Option<crate::cluster::Identity> {
        self.control_fence.lock().ok()?.highest.clone()
    }

    pub fn bind_cluster(
        self: &Arc<Self>,
        generation: u64,
        identity: crate::cluster::Identity,
        sender: Sender,
    ) -> bool {
        let Ok(mut fence) = self.control_fence.lock() else {
            return false;
        };
        if !fence.accepts(&identity)
            || identity.device_id != self.config.device_id
            || identity.instance_id != self.receipts.instance_id
        {
            return false;
        }
        let ready_ack = json!({"type":"ready_ack","cluster":identity});
        let Ok(mut connection) = self.connection.lock() else {
            return false;
        };
        #[cfg(test)]
        if let Some(gate) = self.connection_gate.lock().unwrap().clone() {
            gate.wait();
        }
        // Queue the ack before publishing the receipt sender or advancing the fence.
        if sender.json(&ready_ack).is_err() {
            return false;
        }
        if connection.as_ref().is_some_and(|old| old.online) {
            // Direct takeover fences the old connection even before its unbind.
            self.start_offline_grace(OFFLINE_GRACE);
        }
        *connection = Some(Connection {
            generation,
            sender,
            online: false,
        });
        fence.highest = Some(identity.clone());
        fence.current = Some((generation, identity));
        true
    }

    pub(crate) fn switch_cluster(
        &self,
        old_generation: u64,
        generation: u64,
        identity: crate::cluster::Identity,
        sender: Sender,
    ) -> bool {
        let Ok(mut fence) = self.control_fence.lock() else {
            return false;
        };
        let Ok(mut connection) = self.connection.lock() else {
            return false;
        };
        if !connection
            .as_ref()
            .is_some_and(|old| old.online && old.generation == old_generation)
            || !fence.accepts(&identity)
            || identity.device_id != self.config.device_id
            || identity.instance_id != self.receipts.instance_id
        {
            return false;
        }
        // The candidate already received active. No offline grace timer is needed.
        *connection = Some(Connection {
            generation,
            sender,
            online: true,
        });
        fence.highest = Some(identity.clone());
        fence.current = Some((generation, identity));
        true
    }

    // The session has verified the active frame's identity. A stale session
    // cannot restore online work after its local generation was replaced.
    pub(crate) fn activate_cluster(&self, generation: u64) -> bool {
        let Ok(mut connection) = self.connection.lock() else {
            return false;
        };
        let Some(current) = connection
            .as_mut()
            .filter(|c| c.generation == generation && !c.online)
        else {
            return false;
        };
        self.mark_online();
        current.online = true;
        true
    }

    fn begin_control(&self, identity: Option<&crate::cluster::Identity>) -> bool {
        // Execution admission and connection replacement serialize here. Once
        // admitted, an operation keeps its receipt and concurrency permit while
        // the new control connection is established. Queued old work is denied.
        self.control_fence
            .lock()
            .is_ok_and(|fence| fence.can_start(identity))
    }

    pub fn unbind(self: &Arc<Self>, generation: u64) {
        self.unbind_with_grace(generation, OFFLINE_GRACE);
    }

    fn unbind_with_grace(self: &Arc<Self>, generation: u64, grace: Duration) {
        let Ok(mut fence) = self.control_fence.lock() else {
            return;
        };
        if fence
            .current
            .as_ref()
            .is_some_and(|(g, _)| *g == generation)
        {
            fence.current = None;
        }
        if let Ok(mut connection) = self.connection.lock()
            && let Some(old) = connection.take_if(|c| c.generation == generation)
            && old.online
        {
            self.start_offline_grace(grace);
        }
    }

    fn start_offline_grace(self: &Arc<Self>, grace: Duration) {
        self.processes.mark_offline();
        self.browsers.pause_all();
        let epoch = self.offline_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let runtime = Arc::downgrade(self);
        let deadline = tokio::time::Instant::now() + grace;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(runtime) = runtime.upgrade() {
                runtime.expire_offline(epoch);
            }
        });
    }

    fn expire_offline(&self, epoch: u64) {
        if let Ok(connection) = self.connection.lock()
            && connection.as_ref().is_none_or(|c| !c.online)
            && self.offline_epoch.load(Ordering::Acquire) == epoch
        {
            self.processes.stop_offline_jobs();
            self.browsers.expire_offline();
        }
    }

    pub fn acknowledge(&self, value: &Value) {
        self.receipts.acknowledge(
            value.get("operation_id").unwrap_or(&NULL),
            value.get("instance_id").unwrap_or(&NULL),
        );
    }

    fn notify_receipt(&self, id: &str) {
        let sender = self
            .connection
            .lock()
            .ok()
            .and_then(|connection| connection.as_ref().map(|c| c.sender.clone()));
        let Some(sender) = sender else {
            return;
        };
        if let Some(status) = self.receipt_message(id) {
            let _ = sender.json(&status);
        }
    }

    fn defer_receipt_until_ack(self: &Arc<Self>, id: &str) -> bool {
        let Ok(permit) = self.receipt_ack_timers.clone().try_acquire_owned() else {
            return false;
        };
        let runtime = Arc::downgrade(self);
        let id = id.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            for delay in [
                RECEIPT_ACK_GRACE,
                2 * RECEIPT_ACK_GRACE,
                4 * RECEIPT_ACK_GRACE,
            ] {
                tokio::time::sleep(delay).await;
                let Some(runtime) = runtime.upgrade() else {
                    return;
                };
                if !runtime.receipts.awaiting_ack(&id) {
                    return;
                }
                runtime.notify_receipt(&id);
            }
        });
        true
    }

    fn receipt_message(&self, id: &str) -> Option<Value> {
        self.receipts
            .status(&json!(id), &json!(self.receipts.instance_id))
            .ok()
            .map(|mut status| {
                status["type"] = json!("operation_result");
                status
            })
    }

    pub(crate) async fn resend_receipt(&self, sender: &Sender, id: &str) -> Result<()> {
        if let Some(status) = self.receipt_message(id) {
            sender.json_wait(&status).await?;
        }
        Ok(())
    }

    /// Replaces the lookup that the browser's site policy uses for host names.
    /// Tests use it to say where a name leads.
    #[doc(hidden)]
    pub fn browser_resolver(&self, resolver: crate::browser::sites::Resolver) {
        self.browsers.resolve_with(resolver);
    }

    pub(crate) fn ready_for_update(&self) -> bool {
        self.active.load(Ordering::Acquire) == 0
            && self.responses.load(Ordering::Acquire) == 0
            && self.receipts.quiescent()
            && self.processes.quiescent()
            && self.searches.quiescent()
            && self.browsers.quiescent()
    }
    pub(crate) fn mcp_changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.mcp.enabled.subscribe()
    }
    pub(crate) fn mcp_context(&self) -> (&DeviceConfig, &Policy) {
        (&self.config, &self.policy)
    }

    fn mcp_allowed(&self, op: &str) -> bool {
        self.policy
            .allowed
            .as_ref()
            .is_none_or(|ops| ops.contains(op))
    }

    fn can_check_export(&self) -> bool {
        self.mcp.active()
            && ["get_mcp_settings", "list_mcp_tools", "check_mcp_export"]
                .iter()
                .all(|op| self.mcp_allowed(op))
    }

    fn mcp_view(&self, mut view: Value) -> Value {
        view["checkable"] = self.can_check_export().into();
        view["callable"] = self.mcp_allowed("call_mcp_tool").into();
        view["discoverable"] = self.mcp_allowed("list_mcp_servers").into();
        view
    }

    pub fn info(&self) -> Value {
        let system = system::info();
        let mut operations = vec!["device_info", "get_operation_status"];
        operations.extend_from_slice(FILE_OPERATIONS);
        operations.extend_from_slice(SEARCH_OPERATIONS);
        operations.extend_from_slice(PROCESS_OPERATIONS);
        if self.mcp_allowed("get_mcp_settings") {
            operations.push("get_mcp_settings");
            if self.mcp.active() && self.mcp_allowed("set_mcp_settings") {
                operations.push("set_mcp_settings");
            }
        }
        if self.can_check_export() {
            operations.push("check_mcp_export");
        }
        if self.mcp.active() {
            operations.extend(
                crate::mcp::OPERATIONS
                    .iter()
                    .copied()
                    .filter(|op| self.mcp_allowed(op)),
            );
        }
        let browser = self.browsers.info();
        // Sessions exist only in the v2 runtime, so nothing is offered without it.
        if browser["v2"]["available"] == true {
            operations.extend_from_slice(BROWSER_OPERATIONS);
        }
        if self.startup.is_some() {
            operations.extend_from_slice(STARTUP_OPERATIONS);
        }
        if crate::online_update::supports_install() {
            operations.extend_from_slice(&["get_agent_update", "update_agent"]);
        }
        let access = self.access.snapshot();
        if self.access.path.is_some() {
            operations.extend_from_slice(&["get_device_access", "set_device_access"]);
        }
        let effective = self.policy.effective_operations(&operations, &access);
        let online_edit = self.access.path.is_some()
            && ["get_device_access", "set_device_access"]
                .iter()
                .all(|op| effective.iter().any(|v| v == op));
        let write = self
            .config
            .roots
            .keys()
            .any(|k| !self.policy.readonly_roots.contains(k))
            && effective
                .iter()
                .any(|op| crate::policy::WRITE_OPERATIONS.contains(&op.as_str()));
        let shell = effective.iter().any(|op| op == "start_process");
        let readonly: Vec<_> = self
            .config
            .roots
            .keys()
            .filter(|root| !write || self.policy.readonly_roots.contains(*root))
            .cloned()
            .collect();
        let protected = self.policy.protected_paths();
        let mut limited = Vec::new();
        let mut bytes = 0;
        for path in &protected {
            bytes += serde_json::to_vec(path).map_or(0, |value| value.len()) + 1;
            if bytes > 2048 {
                break;
            }
            limited.push(path.clone());
        }
        let mut inherit_env = self.policy.inherit_env.clone();
        inherit_env.sort();
        let sandbox = self.sandbox.report();
        let (expose, hidden_paths, hidden_files) = self.sandbox.identity_paths();
        let enabled = self.audit.is_some();
        let required = self.audit.as_ref().is_some_and(|audit| audit.required());
        let audit_settings = json!({"enabled":enabled,"required":required});
        let identity = json!({"effective_operations":effective, "readonly_roots":readonly,
            "protected_paths":protected, "sandbox":sandbox, "inherit_env":inherit_env,
            "local_audit":audit_settings, "roots":self.config.roots, "expose":expose, "hiddenPaths":hidden_paths, "hiddenFiles":hidden_files});
        let revision = sha256_hex(&serde_json::to_vec(&identity).expect("policy identity is JSON"));
        let mut audit_health = audit_settings;
        if let Some(audit) = &self.audit
            && let (Some(target), Some(stats)) =
                (audit_health.as_object_mut(), audit.stats().as_object())
        {
            target.extend(stats.clone());
        }
        let hardening = json!({"version":1, "effective_operations":effective, "readonly_roots":readonly,
            "protected_paths":limited, "protected_paths_count":protected.len(),
            "protected_paths_truncated":limited.len() != protected.len(), "sandbox":sandbox,
            "inherit_env":inherit_env, "local_audit":audit_health, "policy_revision":revision});
        json!({"os":system.os, "release":system.release, "machine":system.machine, "hostname":system.hostname,
            "agent_version":env!("CARGO_PKG_VERSION"), "hardening":hardening, "roots":self.config.roots,
            "allow_shell":shell, "allow_write":write,
            "device_access": access::Access::summary(&access,write,shell,online_edit),
            "max_processes":self.config.max_processes, "max_process_seconds":self.config.max_process_seconds,
            "shell":self.config.shell, "file_limit_bytes":1024 * 1024,
            "process_output_limit_chars":256 * 1024,
            "shell_authority":"Agent OS user; file roots do not sandbox shell commands",
            "capabilities":{"handoff":1,"agent_update":if crate::online_update::supports_install(){json!({"protocol":1,"version":env!("CARGO_PKG_VERSION")})}else{Value::Null},"operation_receipts":{"version":1,"instance_id":self.receipts.instance_id,
                "max_records":self.receipts.max_records,"ttl_seconds":self.receipts.ttl.as_secs(),"response_ack":1,"sequence":u8::from(self.receipts.sequence_path.is_some())},
                "request_budget":1,"device_info_match":1,"chunk_encoding":1,"browser":browser,"process_tree_termination":Processes::TREE_TERMINATION,
                "operations":operations},
            "search_limits":{"max_concurrent":2,"max_entries":1000,"max_depth":30,"max_visited":10000,
                "max_result_bytes":256 * 1024,"task_ttl_seconds":30},
            "offline_process_grace_seconds":300,
            "transport_limits":{"max_inflight_operations":ORDINARY_LIMIT,"max_response_bytes":MAX_FRAME,"max_buffered_bytes":MAX_QUEUED_BYTES},
            "chunk_file_limit_bytes":64 * 1024 * 1024})
    }

    fn audit(
        &self,
        request: &Request,
        status: &str,
        result: Option<&Value>,
        error: Option<&str>,
        started: Instant,
    ) -> std::result::Result<(), String> {
        let Some(audit) = &self.audit else {
            return Ok(());
        };
        let record = AuditRecord {
            id: Some(request.id.clone()),
            operation: request.operation.clone(),
            status: status.into(),
            duration_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            params: request.params.clone(),
            result: result.cloned(),
            error: error.map(str::to_owned),
        };
        audit.record(record)
    }

    fn audit_diagnostic(
        self: &Arc<Self>,
        request: &Request,
        status: &str,
        result: Option<&Value>,
        error: Option<&str>,
        started: Instant,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let permit = match Arc::clone(&self.diagnostic_audit).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                audit.note_dropped("AUDIT_DIAGNOSTIC_BUSY");
                return;
            }
        };
        let record = AuditRecord {
            id: Some(request.id.clone()),
            operation: request.operation.clone(),
            status: status.into(),
            duration_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            params: request.params.clone(),
            result: result.cloned(),
            error: error.map(str::to_owned),
        };
        self.active.fetch_add(1, Ordering::AcqRel);
        let flight = DiagnosticFlight {
            runtime: Arc::clone(self),
            permit: Some(permit),
        };
        let audit = Arc::clone(audit);
        tokio::task::spawn_blocking(move || {
            let _ = audit.record(record);
            drop(flight);
        });
    }

    fn execute(self: &Arc<Self>, request: &Request, started: Instant) -> Outcome {
        let diagnostic = matches!(
            request.operation.as_str(),
            "device_info" | "get_operation_status"
        );
        if let Some(denial) = self.policy.denial(&request.operation, &request.params) {
            if self
                .audit(request, "denied", None, Some(&denial.message), started)
                .is_err()
            {
                return Outcome::Failure(Failure::new(
                    "audit_write_failed",
                    "Operation was rejected before execution; local audit failed",
                    "not_sent",
                ));
            }
            return Outcome::Failure(Failure::new(denial.code, denial.message, "not_sent"));
        }
        if self.closing.load(Ordering::Acquire) {
            return Outcome::Failure(Failure::new(
                "operation_busy",
                "Device is shutting down",
                "not_sent",
            ));
        }
        if Instant::now() >= request.deadline {
            return Outcome::Failure(Failure::new(
                "operation_timeout",
                "Request budget expired before execution",
                "not_sent",
            ));
        }
        if !diagnostic
            && self.audit.as_ref().is_some_and(|audit| audit.required())
            && self.audit(request, "started", None, None, started).is_err()
        {
            return Outcome::Failure(Failure::new(
                "audit_write_failed",
                "Operation was not executed because local audit failed",
                "not_sent",
            ));
        }
        if self.closing.load(Ordering::Acquire) {
            return Outcome::Failure(Failure::new(
                "operation_busy",
                "Device is shutting down",
                "not_sent",
            ));
        }
        if Instant::now() >= request.deadline {
            return Outcome::Failure(Failure::new(
                "operation_timeout",
                "Request budget expired before execution",
                "not_sent",
            ));
        }
        let operation = request.operation.as_str();
        // Keep a read lease through write/launch. A completed revocation cannot
        // leave previously queued mutations waiting to start under the old grant.
        let _lease = if crate::policy::WRITE_OPERATIONS.contains(&operation)
            || PROCESS_OPERATIONS.contains(&operation)
            || self.config.roots.contains_key("rdh_personal")
                && (FILE_OPERATIONS.contains(&operation) || SEARCH_OPERATIONS.contains(&operation))
                && !request.owner
        {
            match self.access.authorize(request) {
                Ok(lease) => Some(lease),
                Err(failure) => return Outcome::Failure(failure),
            }
        } else {
            None
        };
        let result = match request.operation.as_str() {
            "get_device_access" | "set_device_access" if request.owner => {
                self.device_access(request)
            }
            "get_mcp_settings" if request.params == json!({}) => {
                Ok(self.mcp.read().as_ref().map_or_else(
                    || json!({"revision":null,"writable":false,"services":[]}),
                    |manager| self.mcp_view(manager.settings(self.mcp_allowed("set_mcp_settings"))),
                ))
            }
            "set_mcp_settings" if self.mcp_allowed("get_mcp_settings") => self
                .mcp
                .read()
                .as_ref()
                .ok_or_else(|| {
                    Failure::new("policy_operation_denied", "Local MCP disabled", "not_sent")
                })
                .and_then(|manager| {
                    manager
                        .change(&request.params, request.deadline)
                        .map(|view| self.mcp_view(view))
                        .map_err(|e| Failure::new(e.code, e.message, e.state))
                }),
            op if crate::mcp::OPERATIONS.contains(&op)
                || (op == "check_mcp_export" && self.can_check_export()) =>
            {
                match self.mcp.read().as_ref() {
                    Some(manager) => tokio::runtime::Handle::current()
                        .block_on(manager.run(op, &request.params, request.deadline))
                        .map_err(|e| Failure::new(e.code, e.message, e.state)),
                    None => Err(Failure::new(
                        "policy_operation_denied",
                        "Local MCP disabled",
                        "not_sent",
                    )),
                }
            }
            operation if BROWSER_OPERATIONS.contains(&operation) => request
                .browser_principal
                .as_ref()
                .ok_or_else(|| {
                    Failure::new(
                        "browser_unauthorized",
                        "Trusted browser identity is required",
                        "not_sent",
                    )
                })
                .and_then(|principal| {
                    self.browsers
                        .dispatch(
                            operation,
                            &request.params,
                            principal,
                            request.deadline,
                            request.receipt_id.as_deref(),
                        )
                        .map_err(|error| Failure::new(error.code, error.code, error.state))
                }),
            "get_agent_update" | "update_agent" if crate::online_update::supports_install() => {
                if !request.params.as_object().is_some_and(|p| p.is_empty()) {
                    Err(Failure::new(
                        "invalid_request",
                        "Unexpected update parameters",
                        "not_sent",
                    ))
                } else {
                    crate::online_update::update_status(
                        (request.operation == "update_agent").then_some(request.id.as_str()),
                        request.deadline,
                    )
                    .map_err(|_| {
                        Failure::new(
                            "update_unavailable",
                            "Agent update unavailable. Check Agent log.",
                            "not_sent",
                        )
                    })
                }
            }
            "device_info" => Ok(self.info()),
            "get_operation_status" => self
                .receipts
                .status(
                    request.params.get("operation_id").unwrap_or(&NULL),
                    request.params.get("instance_id").unwrap_or(&NULL),
                )
                .map_err(Failure::receipt),
            operation if STARTUP_OPERATIONS.contains(&operation) && self.startup.is_some() => {
                let startup = self.startup.as_ref().expect("checked above");
                let params = request
                    .params
                    .as_object()
                    .expect("request params are an object");
                if params
                    .keys()
                    .any(|key| operation == "get_startup" || key != "mode")
                {
                    Err(Failure::new(
                        "invalid_params",
                        "Unknown startup parameter",
                        "not_sent",
                    ))
                } else if operation == "get_startup" {
                    startup
                        .status()
                        .map_err(|error| Failure::new(error.code, error.message, error.state))
                } else {
                    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("");
                    Mode::parse(mode)
                        .and_then(|mode| startup.set(mode, false, request.deadline, &self.closing))
                        .map_err(|error| Failure::new(error.code, error.message, error.state))
                }
            }
            "start_search" if SEARCH_OPERATIONS.contains(&"start_search") => self
                .searches
                .start(&request.params, request.deadline, &self.closing)
                .map_err(|message| match message.as_str() {
                    START_EXPIRED => Failure::new("operation_timeout", message, "not_sent"),
                    SHUTTING_DOWN => Failure::new("operation_busy", message, "not_sent"),
                    _ => Failure::new("agent_error", message, "unknown"),
                }),
            "get_search_results" if SEARCH_OPERATIONS.contains(&"get_search_results") => self
                .searches
                .get(&request.params)
                .map_err(|message| Failure::new("agent_error", message, "unknown")),
            "stop_search" if SEARCH_OPERATIONS.contains(&"stop_search") => self
                .searches
                .stop(&request.params)
                .map_err(|message| Failure::new("agent_error", message, "unknown")),
            "list_searches" if SEARCH_OPERATIONS.contains(&"list_searches") => self
                .searches
                .list()
                .map_err(|message| Failure::new("agent_error", message, "unknown")),
            operation if PROCESS_OPERATIONS.contains(&operation) => self
                .processes
                .dispatch(
                    operation,
                    &request.params,
                    &request.id,
                    request.deadline,
                    &self.closing,
                )
                .map_err(|error| Failure {
                    code: error.code.into(),
                    message: error.message,
                    state: error.state,
                    summary: error.summary,
                }),
            operation if FILE_OPERATIONS.contains(&operation) => self
                .files
                .dispatch_controlled(operation, &request.params, request.deadline, &self.closing)
                .map_err(|message| match message.as_str() {
                    FILE_EXISTS => Failure::new("file_exists", message, "failed"),
                    FILE_HASH_CONFLICT => Failure::new("file_hash_conflict", message, "failed"),
                    MUTATION_DEADLINE_EXPIRED => {
                        Failure::new("operation_timeout", message, "not_sent")
                    }
                    MUTATION_SHUTTING_DOWN => Failure::new("operation_busy", message, "not_sent"),
                    _ if matches!(
                        operation,
                        "list_directory"
                            | "read_file"
                            | "file_info"
                            | "read_file_chunk"
                            | "read_multiple_files"
                            | "search_files"
                    ) =>
                    {
                        Failure::new("agent_error", message, "failed")
                    }
                    _ => Failure::new("agent_error", message, "unknown"),
                }),
            _ => Err(Failure::new("agent_error", "Unknown operation", "unknown")),
        };
        #[cfg(test)]
        if request.operation == "write_file" && result.is_ok() {
            let gate = self.completion_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.wait();
            }
        }
        if diagnostic {
            return match result {
                Ok(value) => {
                    self.audit_diagnostic(request, "ok", Some(&value), None, started);
                    Outcome::Success(value)
                }
                Err(error) => {
                    self.audit_diagnostic(request, "error", None, Some(&error.message), started);
                    Outcome::Failure(error)
                }
            };
        }
        match result {
            Ok(value) => {
                if self
                    .audit(request, "ok", Some(&value), None, started)
                    .is_err()
                {
                    let mut failure = Failure::new(
                        "audit_write_failed",
                        "Operation completed but its outcome could not be audited; inspect before retrying",
                        "succeeded",
                    );
                    failure.summary = result_summary(&value);
                    Outcome::Failure(failure)
                } else {
                    Outcome::Success(value)
                }
            }
            Err(error) => {
                if self
                    .audit(request, "error", None, Some(&error.message), started)
                    .is_err()
                {
                    Outcome::Failure(Failure::new(
                        "audit_write_failed",
                        "Operation failed and its outcome could not be audited; inspect before retrying",
                        "unknown",
                    ))
                } else {
                    Outcome::Failure(error)
                }
            }
        }
    }

    pub fn receive(
        self: &Arc<Self>,
        message: &Value,
        sender: &Sender,
        ids: &ActiveIds,
    ) -> std::result::Result<(), InvalidRequest> {
        let control = message
            .get("cluster")
            .map(|v| serde_json::from_value::<crate::cluster::Identity>(v.clone()))
            .transpose()
            .map_err(|_| InvalidRequest)?;
        if !self
            .control_fence
            .lock()
            .map_err(|_| InvalidRequest)?
            .can_start(control.as_ref())
        {
            return Err(InvalidRequest);
        }
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| id.encode_utf16().count() <= 128)
            .ok_or(InvalidRequest)?;
        let operation = message
            .get("operation")
            .and_then(Value::as_str)
            .filter(|op| op.encode_utf16().count() <= 64)
            .ok_or(InvalidRequest)?;
        let params = message
            .get("params")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Err(InvalidRequest);
        }
        let activity = self
            .activity
            .as_ref()
            .map(|console| console.begin(operation, &params, message));
        let reject = |failure: &Failure| {
            if let Some(call) = &activity {
                call.failure(&failure.code);
            }
            let _ = sender.json(&failure_value(id, failure, None));
        };
        let budget = match message.get("execution_budget_ms") {
            None => RESPONSE_DEADLINE,
            Some(Value::Number(value)) => match value.as_f64().filter(|value| {
                value.is_finite()
                    && value.fract() == 0.0
                    && (1.0..=9_007_199_254_740_991.0).contains(value)
            }) {
                Some(value) => {
                    Duration::from_millis((value as u64).min(RESPONSE_DEADLINE.as_millis() as u64))
                }
                None => {
                    reject(&Failure::new(
                        "operation_timeout",
                        "Request budget expired before execution",
                        "not_sent",
                    ));
                    return Ok(());
                }
            },
            _ => {
                reject(&Failure::new(
                    "operation_timeout",
                    "Request budget expired before execution",
                    "not_sent",
                ));
                return Ok(());
            }
        };
        if operation == "call_mcp_tool" && message.get("operation_receipt").is_none() {
            reject(&Failure::new(
                "operation_unavailable",
                "Local MCP calls require a receipt",
                "not_sent",
            ));
            return Ok(());
        }
        let browser_principal = if BROWSER_OPERATIONS.contains(&operation) {
            let principal = message
                .get("browser_principal")
                .cloned()
                .and_then(|value| serde_json::from_value::<Principal>(value).ok())
                .filter(Principal::valid);
            if principal.is_none()
                || (crate::browser::MUTATIONS.contains(&operation)
                    && message.get("operation_receipt").is_none())
            {
                reject(&Failure::new(
                    "browser_unauthorized",
                    "Trusted identity and mutation receipts are required",
                    "not_sent",
                ));
                return Ok(());
            }
            principal
        } else {
            None
        };
        let deadline = Instant::now() + budget;
        let mut active = ids.lock().map_err(|_| InvalidRequest)?;
        if active.contains(id) {
            return Err(InvalidRequest);
        }
        if self.closing.load(Ordering::Acquire) {
            reject(&Failure::new(
                "operation_busy",
                "Device is shutting down",
                "not_sent",
            ));
            return Ok(());
        }
        let semaphore = if operation == "browser_human"
            && matches!(
                params.get("action").and_then(Value::as_str),
                Some("claim" | "release" | "close")
            ) {
            &self.browser_control
        } else if BROWSER_OPERATIONS.contains(&operation) {
            &self.browser_work
        } else if matches!(
            operation,
            "get_device_access" | "set_device_access" | "get_mcp_settings" | "set_mcp_settings"
        ) {
            // Revocation must remain reachable while all ordinary slots are
            // occupied by slow discovery requests. Checks use ordinary slots.
            &self.mcp_control
        } else if operation == "get_operation_status" {
            &self.status
        } else {
            &self.ordinary
        };
        let permit = match Arc::clone(semaphore).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                reject(&Failure::new("operation_busy", "Device busy", "not_sent"));
                return Ok(());
            }
        };
        let receipt_id = if let Some(receipt) = message.get("operation_receipt") {
            if !receipt.is_object() {
                reject(&Failure::new(
                    "operation_unavailable",
                    "Invalid operation receipt",
                    "not_sent",
                ));
                return Ok(());
            }
            let receipt_id = receipt.get("operation_id").unwrap_or(&NULL);
            let instance = receipt.get("instance_id").unwrap_or(&NULL);
            let fingerprint_params = browser_principal
                .as_ref()
                .map(|principal| json!({"owner":principal.owner,"params":params}));
            match self.receipts.begin_ticketed(
                receipt_id,
                instance,
                operation,
                fingerprint_params.as_ref().unwrap_or(&params),
                receipt.get("ticket"),
            ) {
                Ok(Begin::New) => receipt_id.as_str().map(str::to_owned),
                Ok(Begin::Existing(status)) => {
                    let state = match status["execution_state"].as_str() {
                        Some("running") => "running",
                        Some("succeeded") => "succeeded",
                        Some("failed") => "failed",
                        Some("not_sent") => "not_sent",
                        _ => "unknown",
                    };
                    let mut failure = Failure::new(
                        "operation_unavailable",
                        "Operation already accepted; query its status",
                        state,
                    );
                    failure.summary = status["result_summary"].clone();
                    reject(&failure);
                    return Ok(());
                }
                Err(error) => {
                    reject(&Failure::receipt(error));
                    return Ok(());
                }
            }
        } else {
            None
        };
        active.insert(id.to_owned());
        drop(active);
        self.active.fetch_add(1, Ordering::AcqRel);
        let flight = Arc::new(Flight {
            runtime: Arc::clone(self),
            id: id.to_owned(),
            active_ids: Arc::clone(ids),
            permit: Some(permit),
        });
        let request = Request {
            id: id.to_owned(),
            operation: operation.to_owned(),
            params,
            deadline,
            receipt_id,
            browser_principal,
            owner: message["device_owner"] == true,
        };
        let response_sender = sender.clone();
        let response_id = id.to_owned();
        let info_tag = (operation == "device_info")
            .then(|| {
                message
                    .get("if_info_sha256")?
                    .as_str()
                    .filter(|s| s.len() == 64)
                    .map(str::to_owned)
            })
            .flatten();
        let inline_requested = crate::operations::MUTATIONS.contains(&operation)
            && message
                .pointer("/operation_receipt/response_ack")
                .and_then(Value::as_u64)
                == Some(1);
        let inline_rejection = operation == "start_process"
            && message
                .pointer("/operation_receipt/launch_rejection_ack")
                .and_then(Value::as_u64)
                == Some(1);
        let (done, response) = oneshot::channel();
        self.responses.fetch_add(1, Ordering::AcqRel);
        let response_flight = ResponseFlight(Arc::clone(self));
        let response_operation = Arc::clone(&flight);
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // The blocking executor may have queued this request before a
                // later ready_ack. Starting and changing generation serialize
                // through the same fence; already started work keeps its ID.
                if flight.runtime.begin_control(control.as_ref()) {
                    flight.runtime.execute(&request, started)
                } else {
                    Outcome::Failure(Failure::new(
                        "cluster_connection_stale",
                        "Control connection changed before execution",
                        "not_sent",
                    ))
                }
            }))
            .unwrap_or_else(|_| {
                Outcome::Failure(Failure::new(
                    "agent_error",
                    "Operation failed unexpectedly; inspect before retrying",
                    "unknown",
                ))
            });
            let mut response_receipt = None;
            if let Some(id) = &request.receipt_id {
                match &outcome {
                    Outcome::Success(value) => {
                        flight
                            .runtime
                            .receipts
                            .complete(id, "succeeded", value, None)
                    }
                    Outcome::Failure(error) => flight.runtime.receipts.complete(
                        id,
                        error.state,
                        &error.summary,
                        Some(&error.code),
                    ),
                }
                // A supporting Core commits the refusal and releases quota
                // before ACK. A lost ACK still triggers receipt retransmission.
                let rejected = inline_rejection
                    && matches!(&outcome, Outcome::Failure(e)
                    if e.code=="operation_busy" && e.state=="not_sent" && e.summary.as_object().is_some_and(|s|s.is_empty()));
                if inline_requested
                    && (matches!(outcome, Outcome::Success(_)) || rejected)
                    && flight.runtime.defer_receipt_until_ack(id)
                {
                    response_receipt = Some(id.clone());
                } else {
                    flight.runtime.notify_receipt(id);
                }
            }
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if let Err((_, _, Some(id))) = done.send((outcome, elapsed_ms, response_receipt)) {
                flight.runtime.notify_receipt(&id);
            }
            drop(flight);
        });
        tokio::spawn(async move {
            let _response_flight = response_flight;
            // Execution may outlive the RPC timeout; sending may outlive
            // execution. Keep admission bounded until both owners finish.
            let _response_operation = response_operation;
            let reply =
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), response).await;
            if let Some(call) = &activity {
                match &reply {
                    Ok(Ok((Outcome::Success(_), _, _))) => {}
                    Ok(Ok((Outcome::Failure(error), _, _))) => call.failed(error),
                    Ok(Err(_)) => call.failure("agent_error"),
                    Err(_) => call.failure("operation_timeout"),
                }
            }
            match reply {
                Ok(Ok((Outcome::Success(value), elapsed, receipt))) => {
                    // Policy, fencing, local audit and execution have already completed.
                    // Only the wire encoding may refer to the current socket's hello.
                    if let Some(tag) = info_tag.as_deref().filter(|tag| info_matches(&value, tag)) {
                        if let Some(call) = activity {
                            call.success(&value, elapsed);
                        }
                        send_success(&response_sender, &response_id, json!({"unchanged_info_sha256":tag}), elapsed, None, None).await
                    } else {
                        send_success(&response_sender, &response_id, value, elapsed, receipt.as_deref(), activity).await
                    }
                }
                Ok(Ok((Outcome::Failure(error), elapsed, _))) => {
                    send_failure_wait(&response_sender, &response_id, &error, Some(elapsed)).await
                }
                Ok(Err(_)) => send_failure_wait(
                    &response_sender,
                    &response_id,
                    &Failure::new(
                        "agent_error",
                        "Operation outcome is unknown; inspect before retrying",
                        "unknown",
                    ),
                    None,
                ).await,
                Err(_) => send_failure_wait(
                    &response_sender,
                    &response_id,
                    &Failure::new(
                        "operation_timeout",
                        "Operation deadline exceeded; outcome may be unknown. Inspect before retrying.",
                        "unknown",
                    ),
                    None,
                ).await,
            }
        });
        Ok(())
    }

    pub async fn shutdown(&self) -> bool {
        self.closing.store(true, Ordering::Release);
        self.browsers.stop_all();
        if let Some(mcp) = self.mcp.read().as_ref() {
            mcp.close();
        }
        if let Ok(mut connection) = self.connection.lock() {
            *connection = None;
        }
        let wait = async {
            loop {
                let notified = self.finished.notified();
                if self.active.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
        };
        let processes = Arc::clone(&self.processes);
        let process_shutdown =
            tokio::task::spawn_blocking(move || processes.close(SHUTDOWN_DEADLINE));
        let (
            searches_stopped,
            operations_stopped,
            processes_stopped,
            browsers_stopped,
            mcp_stopped,
        ) = tokio::join!(
            self.searches.close(SHUTDOWN_DEADLINE),
            tokio::time::timeout(SHUTDOWN_DEADLINE, wait),
            tokio::time::timeout(SHUTDOWN_DEADLINE, process_shutdown),
            tokio::time::timeout(SHUTDOWN_DEADLINE, self.browsers.close()),
            tokio::time::timeout(SHUTDOWN_DEADLINE, self.mcp.drain()),
        );
        let stopped = mcp_stopped.is_ok()
            && searches_stopped
            && operations_stopped.is_ok()
            && matches!(processes_stopped, Ok(Ok(true)))
            && matches!(browsers_stopped, Ok(true));
        if stopped {
            self.browsers.release_stopped_storage();
        }
        stopped
    }
}

fn clipped(value: &str, limit: usize) -> String {
    let mut used = 0;
    value
        .chars()
        .take_while(|character| {
            used += character.len_utf16();
            used <= limit
        })
        .collect()
}

async fn send_response(sender: &Sender, message: Message) {
    if !matches!(
        tokio::time::timeout(RESPONSE_SEND_DEADLINE, sender.send_wait(message)).await,
        Ok(Ok(()))
    ) {
        sender.fail();
    }
}

fn info_matches(info: &Value, expected: &str) -> bool {
    serde_json::to_vec(info).is_ok_and(|data| sha256_hex(&data) == expected)
}

async fn send_success(
    sender: &Sender,
    id: &str,
    result: Value,
    elapsed: f64,
    receipt: Option<&str>,
    activity: Option<activity::Call>,
) {
    let encoded = {
        let mut value = json!({"type":"result", "id":id, "execution_ms":elapsed});
        // Move the result into its envelope, then release the JSON tree before
        // waiting for writer capacity. Keep only one encoded response per slot.
        value["result"] = result;
        if let Some(receipt) = receipt {
            value["receipt_ack"] = json!(receipt);
        }
        let encoded = serde_json::to_string(&value);
        let encoded =
            if receipt.is_some() && encoded.as_ref().is_ok_and(|text| text.len() > MAX_FRAME) {
                value
                    .as_object_mut()
                    .expect("response envelope")
                    .remove("receipt_ack");
                serde_json::to_string(&value)
            } else {
                encoded
            };
        if let Some(call) = activity {
            if encoded.as_ref().is_ok_and(|text| text.len() <= MAX_FRAME) {
                call.success(&value["result"], elapsed);
            } else {
                call.failure("result_too_large");
            }
        }
        encoded
    };
    match encoded {
        Ok(encoded) if encoded.len() <= MAX_FRAME => {
            send_response(sender, Message::Text(encoded.into())).await;
        }
        rejected => {
            drop(rejected);
            send_failure_wait(
                sender,
                id,
                &Failure::new(
                    "result_too_large",
                    "Result exceeds the transport limit",
                    "succeeded",
                ),
                None,
            )
            .await
        }
    }
}

async fn send_failure_wait(sender: &Sender, id: &str, failure: &Failure, elapsed: Option<f64>) {
    match serde_json::to_string(&failure_value(id, failure, elapsed)) {
        Ok(encoded) => send_response(sender, Message::Text(encoded.into())).await,
        Err(_) => sender.fail(),
    }
}

fn failure_value(id: &str, failure: &Failure, elapsed: Option<f64>) -> Value {
    let mut value = json!({"type":"result", "id":id, "error":clipped(&failure.message, 1000),
        "error_code":failure.code, "execution_state":failure.state, "result_summary":failure.summary});
    if let Some(elapsed) = elapsed {
        value["execution_ms"] = json!(elapsed);
    }
    value
}

#[cfg(test)]
mod response_tests {
    use super::*;
    use crate::transport::{MAX_QUEUED_MESSAGES, channel};

    #[tokio::test]
    async fn success_frame_preserves_json_and_checks_encoded_byte_limit() {
        let id = "reply-😀";
        let result = json!({"content":"\"\\\n😀", "items":[null, true, 42]});
        let expected = json!({"type":"result","id":id,"result":result,"execution_ms":1.5});
        let (sender, mut rx, failure) = channel();
        send_success(&sender, id, result, 1.5, None, None).await;
        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.message.to_text().unwrap(), expected.to_string());
        drop(frame);
        assert!(sender.idle());
        for extra in [0, 1] {
            let mut content = "\"\\\n😀".to_string();
            let overhead =
                json!({"type":"result","id":id,"result":{"content":content},"execution_ms":1.5})
                    .to_string()
                    .len();
            content.push_str(&"x".repeat(MAX_FRAME - overhead + extra));
            send_success(
                &sender,
                id,
                json!({"content":content}),
                1.5,
                Some("test-receipt"),
                None,
            )
            .await;
            let frame = rx.try_recv().unwrap();
            let text = frame.message.to_text().unwrap();
            let reply: Value = serde_json::from_str(text).unwrap();
            if extra == 0 {
                assert_eq!(text.len(), MAX_FRAME);
                assert!(reply["result"].is_object());
                assert_eq!(reply["execution_ms"], 1.5);
            } else {
                assert!(text.len() < MAX_FRAME);
                assert_eq!(reply["error_code"], "result_too_large");
                assert_eq!(reply["execution_state"], "succeeded");
            }
            assert_eq!(reply["id"], id);
            assert!(!*failure.borrow());
            drop(frame);
            assert!(sender.idle());
        }
    }

    #[tokio::test]
    async fn success_frames_wait_for_temporary_byte_pressure() {
        let (sender, mut rx, failure) = channel();
        let content = "x".repeat(1536 * 1024);
        for id in ["one", "two"] {
            send_success(&sender, id, json!({"content":content}), 0.0, None, None).await;
        }
        let third = send_success(
            &sender,
            "three",
            json!({"content":content}),
            0.0,
            None,
            None,
        );
        tokio::pin!(third);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut third)
                .await
                .is_err()
        );
        assert!(!*failure.borrow());
        let first = rx.recv().await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(first.message.to_text().unwrap()).unwrap()["id"],
            "one"
        );
        drop(first);
        tokio::time::timeout(Duration::from_secs(1), third)
            .await
            .unwrap();
        for id in ["two", "three"] {
            let frame = rx.recv().await.unwrap();
            let result: Value = serde_json::from_str(frame.message.to_text().unwrap()).unwrap();
            assert_eq!(result["id"], id);
            assert_eq!(result["result"]["content"], content);
        }
        assert!(!*failure.borrow());
        assert!(sender.idle());
    }

    #[tokio::test]
    async fn success_frame_waits_for_message_capacity_and_fails_on_deadline() {
        let (sender, _rx, failure) = channel();
        for _ in 0..MAX_QUEUED_MESSAGES {
            send_success(&sender, "reply", json!({"ok":true}), 0.0, None, None).await;
        }
        assert!(!*failure.borrow());
        let started = Instant::now();
        tokio::time::timeout(
            RESPONSE_SEND_DEADLINE + Duration::from_secs(1),
            send_success(&sender, "overflow", json!({"ok":true}), 0.0, None, None),
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= RESPONSE_SEND_DEADLINE);
        assert!(*failure.borrow());
    }
}

#[cfg(all(
    test,
    any(
        target_os = "linux",
        all(
            target_os = "macos",
            feature = "experimental-macos-files",
            feature = "experimental-macos-processes",
            feature = "experimental-macos-audit"
        )
    )
))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    use crate::transport::{Frame, channel};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "rdh-rpc-{}-{}",
                std::process::id(),
                crate::random::hex_token::<8>().unwrap()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn runtime(&self, audit: Option<Arc<AuditLog>>) -> Arc<Runtime> {
            let config = DeviceConfig::parse(json!({
                "gateway_url":"http://localhost:80", "device_id":"fixture",
                "token":"t".repeat(32), "roots":{"work":self.0}, "allow_write":true, "allow_shell":true
            }))
            .unwrap();
            Runtime::new(config, Policy::default(), audit).unwrap()
        }

        fn audit(&self) -> Arc<AuditLog> {
            Arc::new(AuditLog::open(&self.0.join("audit"), "fixture", 4096, 2, true).unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // Release a blocked worker even when an assertion fails.
    struct GateGuard(Arc<CompletionGate>);

    impl Drop for GateGuard {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    fn ids() -> ActiveIds {
        Arc::new(Mutex::new(HashSet::new()))
    }

    fn write(id: &str, budget_ms: u64, receipt: Option<(&str, &str)>) -> Value {
        let mut request = json!({"type":"request", "id":id, "operation":"write_file",
            "execution_budget_ms":budget_ms,
            "params":{"root":"work", "path":"output", "content":"one effect"}});
        if let Some((operation_id, instance_id)) = receipt {
            request["operation_receipt"] =
                json!({"operation_id":operation_id, "instance_id":instance_id});
        }
        request
    }

    async fn next_frame(rx: &mut mpsc::Receiver<Frame>) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for frame")
            .expect("frame channel closed");
        let text = frame.message.into_text().unwrap();
        serde_json::from_str(&text).unwrap()
    }

    async fn result(rx: &mut mpsc::Receiver<Frame>, id: &str) -> Value {
        loop {
            let value = next_frame(rx).await;
            if value["type"] == "result" && value["id"] == id {
                return value;
            }
        }
    }

    async fn wait_finished(runtime: &Runtime) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notified = runtime.finished.notified();
                if runtime.active.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("worker did not finish");
    }

    #[tokio::test]
    async fn live_device_info_uses_only_a_matching_validator() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, _) = channel();
        let ids = ids();
        let full = runtime.info();
        let tag = sha256_hex(&serde_json::to_vec(&full).unwrap());
        for (id, hint) in [
            ("legacy", None),
            ("same", Some(tag.clone())),
            ("changed", Some("0".repeat(64))),
        ] {
            let mut request = json!({"id":id,"operation":"device_info","params":{}});
            if let Some(value) = hint {
                request["if_info_sha256"] = json!(value);
            }
            runtime.receive(&request, &sender, &ids).unwrap();
            let reply = result(&mut rx, id).await;
            wait_finished(&runtime).await;
            assert!(reply["execution_ms"].is_number());
            if id == "same" {
                assert_eq!(reply["result"], json!({"unchanged_info_sha256":tag}));
                let wire = serde_json::to_vec(&reply).unwrap().len();
                let raw = serde_json::to_vec(&full).unwrap().len();
                eprintln!("device_info result bytes {raw}, match frame {wire}");
                assert!(wire < raw);
            } else {
                assert_eq!(reply["result"], full);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "manual optimized RPC latency comparison"]
    async fn activity_rpc_cost() {
        use crate::cli::Level;
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("sample"), b"test").unwrap();
        let request =
            json!({"id":"read","operation":"read_file","params":{"root":"work","path":"sample"}});
        for level in [
            Level::Quiet,
            Level::Normal,
            Level::Debug,
            Level::Normal,
            Level::Quiet,
        ] {
            let mut runtime = fixture.runtime(None);
            Arc::get_mut(&mut runtime).unwrap().activity = (level != Level::Quiet).then(|| {
                activity::Console::with_writer(level, std::fs::File::create("/dev/null").unwrap())
                    .unwrap()
            });
            let (sender, mut rx, _) = channel();
            let ids = ids();
            let mut times = Vec::new();
            for i in 0..3200 {
                let start = Instant::now();
                runtime.receive(&request, &sender, &ids).unwrap();
                let reply = result(&mut rx, "read").await;
                let ns = start.elapsed().as_nanos();
                assert_eq!(reply["result"]["content"], "test");
                wait_finished(&runtime).await;
                if i >= 200 {
                    times.push(ns);
                }
            }
            times.sort_unstable();
            let dropped = runtime.activity.as_ref().map_or(0, |c| c.dropped());
            eprintln!(
                "{level:?} read_file n=3000 median_ns={} p95_ns={} dropped={dropped}",
                times[1500], times[2850]
            );
            assert!(runtime.shutdown().await);
        }
    }

    #[tokio::test]
    async fn blocked_console_cannot_stall_rpc_or_shutdown() {
        struct Blocked(std::sync::mpsc::Receiver<()>);
        impl std::io::Write for Blocked {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let fixture = Fixture::new();
        let mut runtime = fixture.runtime(None);
        let (release, gate) = std::sync::mpsc::channel();
        let console =
            activity::Console::with_writer(crate::cli::Level::Debug, Blocked(gate)).unwrap();
        Arc::get_mut(&mut runtime).unwrap().activity = Some(console.clone());
        let (sender, mut rx, _) = channel();
        let ids = ids();
        for i in 0..200 {
            let id = i.to_string();
            let req = json!({"id":id,"operation":"read_file","execution_budget_ms":0,"params":{}});
            runtime.receive(&req, &sender, &ids).unwrap();
            assert_eq!(
                result(&mut rx, &id).await["error_code"],
                "operation_timeout"
            );
        }
        assert!(console.dropped() > 0);
        runtime
            .receive(&write("write", 5000, None), &sender, &ids)
            .unwrap();
        assert_eq!(result(&mut rx, "write").await["result"]["size_bytes"], 10);
        assert!(runtime.shutdown().await);
        drop(release);
    }

    #[tokio::test]
    async fn completed_file_read_errors_have_a_terminal_state() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, _) = channel();
        for operation in ["read_file", "file_info"] {
            let request = json!({"type":"request", "id":operation, "operation":operation,
                "execution_budget_ms":5000, "params":{"root":"work", "path":"missing"}});
            runtime.receive(&request, &sender, &ids()).unwrap();
            let reply = result(&mut rx, operation).await;
            assert_eq!(reply["error_code"], "agent_error");
            assert_eq!(reply["execution_state"], "failed");
        }
    }

    #[tokio::test]
    async fn negotiated_write_receipts_recover_a_missing_ack_without_reexecution() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, _) = channel();
        assert!(runtime.bind(1, sender.clone()));
        let confirmed = "2".repeat(32);
        let unconfirmed = "3".repeat(32);
        let instance = &runtime.receipts.instance_id;
        for (index, op) in [&confirmed, &unconfirmed].into_iter().enumerate() {
            let mut request = write(op, 5000, Some((op, instance)));
            request["operation_receipt"]["response_ack"] = json!(1);
            request["params"]["path"] = json!(format!("out-{index}"));
            runtime.receive(&request, &sender, &ids()).unwrap();
            let reply = next_frame(&mut rx).await;
            assert_eq!(reply["type"], "result");
            assert_eq!(reply["receipt_ack"].as_str(), Some(op.as_str()));
            assert!(reply["result"]["sha256"].is_string());
            if index == 0 {
                runtime.acknowledge(&json!({"operation_id":op,"instance_id":instance}));
            }
        }
        std::fs::write(fixture.0.join("out-1"), "after execution").unwrap();
        let fallback = next_frame(&mut rx).await;
        assert_eq!(fallback["type"], "operation_result");
        assert_eq!(fallback["operation_id"], unconfirmed);
        assert_eq!(fallback["execution_state"], "succeeded");
        assert_eq!(
            std::fs::read_to_string(fixture.0.join("out-1")).unwrap(),
            "after execution"
        );
        assert_eq!(runtime.receipts.pending(), vec![unconfirmed]);
    }

    #[tokio::test]
    async fn directory_creation_can_acknowledge_in_the_response() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, _) = channel();
        assert!(runtime.bind(1, sender.clone()));
        let op = "4".repeat(32);
        let instance = &runtime.receipts.instance_id;
        let mut request = write("mkdir", 5000, Some((&op, instance)));
        request["operation"] = json!("make_directory");
        request["params"] = json!({"root":"work", "path":"new-dir"});
        request["operation_receipt"]["response_ack"] = json!(1);
        runtime.receive(&request, &sender, &ids()).unwrap();
        let reply = next_frame(&mut rx).await;
        assert_eq!(reply["type"], "result");
        assert_eq!(reply["receipt_ack"], op);
        assert!(fixture.0.join("new-dir").is_dir());
        runtime.acknowledge(&json!({"operation_id":op,"instance_id":instance}));
        assert!(runtime.receipts.pending().is_empty());
    }

    #[tokio::test]
    async fn file_hash_conflicts_are_failed_and_preserve_contents_and_receipts() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, _) = channel();
        std::fs::write(fixture.0.join("output"), b"current").unwrap();
        for (index, operation) in ["write_file", "edit_file"].iter().enumerate() {
            let id = format!("conflict-{index}");
            let oid = format!("{index:032x}");
            let mut request = write(&id, 5000, Some((&oid, &runtime.receipts.instance_id)));
            request["operation"] = json!(operation);
            request["params"] =
                json!({"root":"work", "path":"output", "expected_sha256":sha256_hex(b"old")});
            if *operation == "write_file" {
                request["params"]["content"] = json!("must not overwrite");
            } else {
                request["params"]["old_text"] = json!("current");
                request["params"]["new_text"] = json!("must not overwrite");
            }
            runtime.receive(&request, &sender, &ids()).unwrap();
            let rejected = result(&mut rx, &id).await;
            assert_eq!(rejected["error_code"], "file_hash_conflict");
            assert_eq!(rejected["execution_state"], "failed");
            assert_eq!(std::fs::read(fixture.0.join("output")).unwrap(), b"current");
            let receipt = runtime
                .receipts
                .status(&json!(oid), &json!(runtime.receipts.instance_id))
                .unwrap();
            assert_eq!(receipt["error_code"], "file_hash_conflict");
            assert_eq!(receipt["execution_state"], "failed");
        }
        let oid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let mut request = write("exists", 5000, Some((oid, &runtime.receipts.instance_id)));
        request["params"]["expected_sha256"] = json!("");
        runtime.receive(&request, &sender, &ids()).unwrap();
        let rejected = result(&mut rx, "exists").await;
        assert_eq!(rejected["error_code"], "file_exists");
        assert_eq!(rejected["execution_state"], "failed");
        assert_eq!(std::fs::read(fixture.0.join("output")).unwrap(), b"current");
        let receipt = runtime
            .receipts
            .status(&json!(oid), &json!(runtime.receipts.instance_id))
            .unwrap();
        assert_eq!(receipt["error_code"], "file_exists");
        assert_eq!(receipt["execution_state"], "failed");
        let mut request = write("valid", 5000, None);
        request["params"]["expected_sha256"] = json!(sha256_hex(b"current"));
        runtime.receive(&request, &sender, &ids()).unwrap();
        assert!(result(&mut rx, "valid").await["result"]["sha256"].is_string());
        assert_eq!(
            std::fs::read(fixture.0.join("output")).unwrap(),
            b"one effect"
        );
        assert!(runtime.shutdown().await);
    }

    fn cluster_identity(runtime: &Runtime, generation: i64) -> crate::cluster::Identity {
        crate::cluster::Identity {
            device_id: "fixture".into(),
            node_id: "node".into(),
            boot_id: format!("boot{generation}"),
            connection_id: format!("conn{generation}"),
            generation,
            instance_id: runtime.receipts.instance_id.clone(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_ready_ack_precedes_concurrent_completion_notification() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let id = "d".repeat(32);
        let instance = json!(runtime.receipts.instance_id);
        runtime
            .receipts
            .begin(&json!(id), &instance, "write_file", &json!({}))
            .unwrap();
        runtime
            .receipts
            .complete(&id, "succeeded", &json!({}), None);
        let gate = Arc::new(CompletionGate::default());
        let _release = GateGuard(gate.clone());
        *runtime.connection_gate.lock().unwrap() = Some(gate.clone());
        let (sender, mut rx, _) = channel();
        let binding = {
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || {
                runtime.bind_cluster(1, cluster_identity(&runtime, 1), sender)
            })
        };
        tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
            .await
            .unwrap();
        // Publication and the first frame are protected from the completion
        // path by the connection lock while the handshake is paused here.
        assert!(runtime.connection.try_lock().is_err());
        let notification = {
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || runtime.notify_receipt(&id))
        };
        gate.release();
        assert!(binding.await.unwrap());
        notification.await.unwrap();
        assert_eq!(next_frame(&mut rx).await["type"], "ready_ack");
        assert_eq!(next_frame(&mut rx).await["type"], "operation_result");
        assert!(runtime.shutdown().await);
    }

    #[tokio::test]
    async fn failed_ready_ack_does_not_publish_new_control_connection() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let first = cluster_identity(&runtime, 1);
        let second = cluster_identity(&runtime, 2);
        let (old_sender, mut old_rx, _) = channel();
        assert!(runtime.bind_cluster(1, first.clone(), old_sender));
        next_frame(&mut old_rx).await;
        let (closed_sender, closed_rx, _) = channel();
        drop(closed_rx);
        assert!(!runtime.bind_cluster(2, second.clone(), closed_sender));
        assert_eq!(runtime.last_cluster_identity(), Some(first.clone()));
        assert!(runtime.begin_control(Some(&first)));
        assert!(!runtime.begin_control(Some(&second)));
        assert_eq!(
            runtime
                .connection
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .generation,
            1
        );
        assert!(runtime.shutdown().await);
    }

    #[tokio::test]
    async fn blocked_responses_keep_admission_slots_until_writer_closes() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, mut rx, failure) = channel();
        for _ in 0..crate::transport::MAX_QUEUED_MESSAGES {
            sender.json(&json!({"queued":true})).unwrap();
        }
        let active_ids = ids();
        for index in 0..ORDINARY_LIMIT {
            runtime
                .receive(
                    &json!({"id":format!("info-{index}"),"operation":"device_info"}),
                    &sender,
                    &active_ids,
                )
                .unwrap();
        }
        // Work completes quickly, but completed responses cannot enter the
        // full queue. No Flight may retire before that queue drains/closes.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), runtime.finished.notified())
                .await
                .is_err()
        );
        assert_eq!(runtime.ordinary.available_permits(), 0);
        assert_eq!(active_ids.lock().unwrap().len(), ORDINARY_LIMIT);
        assert!(!*failure.borrow());
        rx.close();
        wait_finished(&runtime).await;
        assert_eq!(runtime.ordinary.available_permits(), ORDINARY_LIMIT);
        assert!(active_ids.lock().unwrap().is_empty());
        assert!(*failure.borrow());
        assert!(runtime.shutdown().await);
    }

    #[tokio::test]
    async fn blocked_response_send_deadline_releases_admission_during_shutdown() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, _rx, failure) = channel();
        for _ in 0..crate::transport::MAX_QUEUED_MESSAGES {
            sender.json(&json!({"queued":true})).unwrap();
        }
        runtime
            .receive(
                &json!({"id":"info","operation":"device_info"}),
                &sender,
                &ids(),
            )
            .unwrap();
        // Keep the writer open but permanently stalled: shutdown must finish
        // after the five-second send budget, within its six-second deadline.
        assert!(
            tokio::time::timeout(
                SHUTDOWN_DEADLINE + Duration::from_secs(1),
                runtime.shutdown()
            )
            .await
            .unwrap()
        );
        assert_eq!(runtime.ordinary.available_permits(), ORDINARY_LIMIT);
        assert!(*failure.borrow());
    }

    #[test]
    fn cluster_fence_rejects_work_queued_before_a_new_ready_ack() {
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
            let fixture = Fixture::new();
            let runtime = fixture.runtime(None);
            let (sender, mut rx, _) = channel();
            let first = cluster_identity(&runtime, 1);
            let second = cluster_identity(&runtime, 2);
            assert!(runtime.bind_cluster(1, first.clone(), sender.clone()));
            assert_eq!(next_frame(&mut rx).await["type"], "ready_ack");
            let (entered, waiting) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered.send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            });
            waiting.await.unwrap();
            let mut request = write("queued", 5000, None);
            request["cluster"] = json!(first);
            runtime.receive(&request, &sender, &ids()).unwrap();
            assert!(runtime.bind_cluster(2, second.clone(), sender.clone()));
            assert_eq!(next_frame(&mut rx).await["cluster"], json!(second));
            release.send(()).unwrap();
            blocker.await.unwrap();
            let rejected = result(&mut rx, "queued").await;
            assert_eq!(rejected["error_code"], "cluster_connection_stale");
            assert_eq!(rejected["execution_state"], "not_sent");
            assert!(!fixture.0.join("output").exists());
            assert!(!runtime.bind_cluster(3, first.clone(), sender.clone()));
            assert!(runtime.receive(&request, &sender, &ids()).is_err());
            runtime.unbind(1); // Delayed cleanup cannot retire the successor.
            request["cluster"] = json!(second);
            request["id"] = json!("new");
            runtime.receive(&request, &sender, &ids()).unwrap();
            assert!(result(&mut rx, "new").await["result"]["sha256"].is_string());
            assert!(runtime.shutdown().await);
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cluster_handover_keeps_started_work_and_delivers_its_receipt_on_the_successor() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let gate = Arc::new(CompletionGate::default());
        let _release_on_failure = GateGuard(gate.clone());
        *runtime.completion_gate.lock().unwrap() = Some(gate.clone());
        let (old_sender, mut old_rx, _) = channel();
        let (new_sender, mut new_rx, _) = channel();
        let first = cluster_identity(&runtime, 1);
        let second = cluster_identity(&runtime, 2);
        assert!(runtime.bind_cluster(1, first.clone(), old_sender.clone()));
        next_frame(&mut old_rx).await;
        let operation_id = "c".repeat(32);
        let mut request = write(
            "running",
            5000,
            Some((&operation_id, &runtime.receipts.instance_id)),
        );
        request["cluster"] = json!(first);
        runtime.receive(&request, &old_sender, &ids()).unwrap();
        // The write has happened, but execution and its ordinary concurrency
        // permit are still held until this explicit completion barrier opens.
        tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
            .await
            .unwrap();
        let available = runtime.ordinary.available_permits();
        assert!(runtime.active.load(Ordering::Acquire) > 0);
        runtime.unbind(1);
        assert!(runtime.bind_cluster(2, second.clone(), new_sender.clone()));
        assert_eq!(next_frame(&mut new_rx).await["cluster"], json!(second));
        assert_eq!(runtime.ordinary.available_permits(), available);
        assert!(runtime.receive(&request, &old_sender, &ids()).is_err());
        gate.release();
        assert!(result(&mut old_rx, "running").await["result"]["sha256"].is_string());
        loop {
            let receipt = next_frame(&mut new_rx).await;
            if receipt["type"] == "operation_result" && receipt["execution_state"] == "succeeded" {
                assert_eq!(receipt["operation_id"], operation_id);
                break;
            }
        }
        // Replaying the operation through the new generation must not write again.
        std::fs::write(fixture.0.join("output"), "after the original write").unwrap();
        request["cluster"] = json!(second);
        request["id"] = json!("replay");
        runtime.receive(&request, &new_sender, &ids()).unwrap();
        let replay = result(&mut new_rx, "replay").await;
        assert_eq!(replay["execution_state"], "succeeded");
        assert_eq!(
            std::fs::read_to_string(fixture.0.join("output")).unwrap(),
            "after the original write"
        );
        assert!(!runtime.bind_cluster(3, first, old_sender));
        runtime.unbind(1);
        assert_eq!(runtime.last_cluster_identity(), Some(second));
        assert!(runtime.shutdown().await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admission_reserves_status_slot_and_shutdown_cancels_queued_writes() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let files = Arc::clone(&runtime.files);
        let (locked, wait_locked) = oneshot::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = files.hold_mutation_for_test();
            let _ = locked.send(());
            let _ = wait_release.recv();
        });
        wait_locked.await.unwrap();
        let (sender, mut rx, _) = channel();
        let ids = ids();
        for index in 0..ORDINARY_LIMIT {
            runtime
                .receive(&write(&format!("write-{index}"), 5000, None), &sender, &ids)
                .unwrap();
        }
        assert_eq!(runtime.active.load(Ordering::Acquire), ORDINARY_LIMIT);
        runtime
            .receive(&write("overflow", 5000, None), &sender, &ids)
            .unwrap();
        assert_eq!(
            result(&mut rx, "overflow").await["error_code"],
            "operation_busy"
        );
        let status = json!({"type":"request", "id":"status", "operation":"get_operation_status",
            "params":{"operation_id":"a".repeat(32), "instance_id":runtime.receipts.instance_id}});
        runtime.receive(&status, &sender, &ids).unwrap();
        assert_eq!(
            result(&mut rx, "status").await["result"]["execution_state"],
            "unknown"
        );
        assert!(runtime.shutdown().await);
        for _ in 0..ORDINARY_LIMIT {
            let frame = next_frame(&mut rx).await;
            assert_eq!(frame["error_code"], "operation_busy");
            assert_eq!(frame["execution_state"], "not_sent");
        }
        assert!(!fixture.0.join("output").exists());
        assert_eq!(runtime.ordinary.available_permits(), ORDINARY_LIMIT);
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timed_out_effect_remains_owned_and_receipt_replays_after_reconnect() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let gate = Arc::new(CompletionGate::default());
        let _release_on_failure = GateGuard(gate.clone());
        *runtime.completion_gate.lock().unwrap() = Some(gate.clone());
        let (sender, mut rx, _) = channel();
        let ids = ids();
        runtime.bind(1, sender.clone());
        let operation_id = "a".repeat(32);
        let request = write(
            "write",
            200,
            Some((&operation_id, &runtime.receipts.instance_id)),
        );
        runtime.receive(&request, &sender, &ids).unwrap();
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("output")).unwrap(),
            b"one effect"
        );
        let timeout = result(&mut rx, "write").await;
        assert_eq!(timeout["error_code"], "operation_timeout");
        assert_eq!(timeout["execution_state"], "unknown");
        assert_eq!(runtime.ordinary.available_permits(), ORDINARY_LIMIT - 1);
        assert_eq!(
            runtime
                .receipts
                .status(&json!(operation_id), &json!(runtime.receipts.instance_id))
                .unwrap()["execution_state"],
            "running"
        );
        let mut duplicate = request.clone();
        duplicate["id"] = json!("duplicate-running");
        duplicate["execution_budget_ms"] = json!(1000);
        runtime.receive(&duplicate, &sender, &ids).unwrap();
        let already_running = result(&mut rx, "duplicate-running").await;
        assert_eq!(already_running["error_code"], "operation_unavailable");
        assert_eq!(already_running["execution_state"], "running");
        runtime.unbind(1);
        gate.release();
        wait_finished(&runtime).await;
        let (new_sender, mut new_rx, _) = channel();
        runtime.bind(2, new_sender.clone());
        runtime
            .resend_receipt(&new_sender, &operation_id)
            .await
            .unwrap();
        let replay = next_frame(&mut new_rx).await;
        assert_eq!(replay["type"], "operation_result");
        assert_eq!(replay["operation_id"], operation_id);
        assert_eq!(replay["execution_state"], "succeeded");
        runtime.acknowledge(
            &json!({"operation_id":operation_id, "instance_id":runtime.receipts.instance_id}),
        );
        let (third_sender, mut third_rx, _) = channel();
        runtime.bind(3, third_sender.clone());
        assert!(third_rx.try_recv().is_err());
        duplicate["id"] = json!("duplicate-complete");
        runtime.receive(&duplicate, &third_sender, &ids).unwrap();
        let already_done = result(&mut third_rx, "duplicate-complete").await;
        assert_eq!(already_done["error_code"], "operation_unavailable");
        assert_eq!(already_done["execution_state"], "succeeded");
        assert_eq!(
            std::fs::read(fixture.0.join("output")).unwrap(),
            b"one effect"
        );
        assert!(runtime.shutdown().await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_audit_failure_distinguishes_before_and_after_effect() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(Some(fixture.audit()));
        let (sender, mut rx, _) = channel();
        let active_ids = ids();
        let log = fixture.0.join("audit/fixture.jsonl");
        std::fs::rename(&log, fixture.0.join("audit/unavailable.jsonl")).unwrap();
        let operation_id = "b".repeat(32);
        runtime
            .receive(
                &write(
                    "before",
                    1000,
                    Some((&operation_id, &runtime.receipts.instance_id)),
                ),
                &sender,
                &active_ids,
            )
            .unwrap();
        let before = result(&mut rx, "before").await;
        assert_eq!(before["error_code"], "audit_write_failed");
        assert_eq!(before["execution_state"], "not_sent");
        assert!(!fixture.0.join("output").exists());
        assert!(runtime.shutdown().await);

        let fixture = Fixture::new();
        let runtime = fixture.runtime(Some(fixture.audit()));
        let gate = Arc::new(CompletionGate::default());
        let _release_on_failure = GateGuard(gate.clone());
        *runtime.completion_gate.lock().unwrap() = Some(gate.clone());
        let (sender, mut rx, _) = channel();
        let operation_id = "c".repeat(32);
        runtime
            .receive(
                &write(
                    "after",
                    2000,
                    Some((&operation_id, &runtime.receipts.instance_id)),
                ),
                &sender,
                &ids(),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("output")).unwrap(),
            b"one effect"
        );
        std::fs::rename(
            fixture.0.join("audit/fixture.jsonl"),
            fixture.0.join("audit/unavailable.jsonl"),
        )
        .unwrap();
        gate.release();
        let after = result(&mut rx, "after").await;
        assert_eq!(after["error_code"], "audit_write_failed");
        assert_eq!(after["execution_state"], "succeeded");
        let receipt = runtime
            .receipts
            .status(&json!(operation_id), &json!(runtime.receipts.instance_id))
            .unwrap();
        assert_eq!(receipt["execution_state"], "succeeded");
        assert_eq!(receipt["error_code"], "audit_write_failed");
        assert!(receipt["result_summary"]["sha256"].is_string());
        assert!(runtime.shutdown().await);
    }

    #[tokio::test(start_paused = true)]
    async fn cluster_offline_grace_is_cancelled_only_by_active() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(None);
        let (sender, _rx, _) = channel();
        let ready = |generation| {
            assert!(runtime.bind_cluster(
                generation,
                cluster_identity(&runtime, generation as i64),
                sender.clone(),
            ));
        };
        let process = |operation: &str, params: Value| {
            runtime.processes.dispatch(
                operation,
                &params,
                "offline-test",
                Instant::now() + Duration::from_secs(5),
                &runtime.closing,
            )
        };
        let start = || {
            process(
                "start_process",
                json!({"root":"work", "command":"/bin/sleep 60", "wait_seconds":0}),
            )
        };
        ready(1);
        assert!(runtime.activate_cluster(1));
        let job = start().unwrap();
        let status =
            || process("read_process", json!({"job_id":job["job_id"]})).unwrap()["status"].clone();

        runtime.unbind(1);
        tokio::time::sleep(Duration::from_secs(250)).await;
        ready(2);
        assert_eq!(start().unwrap_err().code, "operation_busy");
        assert!(runtime.activate_cluster(2));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(status(), "running", "active must cancel the old deadline");

        runtime.unbind(2);
        let deadline = tokio::time::Instant::now() + OFFLINE_GRACE;
        for generation in [3, 4] {
            tokio::time::sleep(Duration::from_secs(100)).await;
            ready(generation);
            runtime.unbind(generation); // No active: the deadline must not move.
        }
        ready(5); // A sender remains published across the original deadline.
        assert!(!runtime.activate_cluster(4));
        tokio::time::sleep_until(deadline - Duration::from_secs(1)).await;
        assert_eq!(status(), "running");
        tokio::time::sleep_until(deadline + Duration::from_secs(1)).await;
        assert_eq!(status(), "terminated");
        assert!(runtime.activate_cluster(5));
        assert_eq!(start().unwrap()["status"], "running");

        tokio::time::resume();
        assert!(runtime.shutdown().await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn process_survives_reconnect_but_expires_on_the_original_offline_deadline() {
        let fixture = Fixture::new();
        let runtime = fixture.runtime(Some(fixture.audit()));
        let (sender, mut rx, _) = channel();
        let ids = ids();
        runtime.bind(1, sender.clone());
        let request = json!({"type":"request", "id":"first-process", "operation":"start_process",
            "params":{"root":"work", "command":"/bin/sleep 10", "wait_seconds":0}});
        runtime.receive(&request, &sender, &ids).unwrap();
        let first = result(&mut rx, "first-process").await;
        let first_id = first["result"]["job_id"].as_str().unwrap().to_owned();
        assert_eq!(first["result"]["status"], "running");

        runtime.unbind_with_grace(1, Duration::from_millis(180));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let (sender2, mut rx2, _) = channel();
        runtime.bind(2, sender2.clone());
        tokio::time::sleep(Duration::from_millis(190)).await;
        let read = || {
            runtime
                .processes
                .dispatch(
                    "read_process",
                    &json!({"job_id":first_id}),
                    "read",
                    Instant::now() + Duration::from_secs(1),
                    &runtime.closing,
                )
                .unwrap()
        };
        assert_eq!(
            read()["status"],
            "running",
            "an old offline timer stopped a reconnected job"
        );

        runtime.unbind_with_grace(2, Duration::from_millis(180));
        tokio::time::sleep(Duration::from_millis(80)).await;
        // A connection attempt that never became ready must not reset the timer.
        runtime.unbind_with_grace(3, Duration::from_secs(10));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let state = read();
                if state["status"] == "terminated" && state["cleanup_pending"] == false {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("offline process did not stop and clean up");

        runtime.bind(4, sender2.clone());
        let next = json!({"type":"request", "id":"second-process", "operation":"start_process",
            "params":{"root":"work", "command":"printf fresh", "wait_seconds":1}});
        runtime.receive(&next, &sender2, &ids).unwrap();
        let second = result(&mut rx2, "second-process").await;
        assert_eq!(second["result"]["status"], "exited");
        assert_eq!(second["result"]["output"], "fresh");
        let audit = std::fs::read_to_string(fixture.0.join("audit/fixture.jsonl")).unwrap();
        let entries: Vec<Value> = audit
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for id in ["first-process", "second-process"] {
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| entry["id"] == id && entry["op"] == "process_exit")
                    .count(),
                1
            );
        }
        assert!(!audit.contains("/bin/sleep 10") && !audit.contains("printf fresh"));
        assert!(runtime.shutdown().await);
    }
}
