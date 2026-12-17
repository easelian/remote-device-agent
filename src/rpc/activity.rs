//! Best-effort terminal display. Only bounded, single-line summaries
//! cross the channel. Audit persistence and transport never wait for this sink.
mod preview;
mod render;
use super::{
    BROWSER_OPERATIONS, FILE_OPERATIONS, PROCESS_OPERATIONS, SEARCH_OPERATIONS, STARTUP_OPERATIONS,
};
use crate::cli::Level;
use serde_json::Value;
use std::{
    fmt,
    hash::{BuildHasher, RandomState},
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CAPACITY: usize = 128;
const POLLS: [&str; 4] = [
    "read_process",
    "get_search_results",
    "get_operation_status",
    "get_agent_update",
];

// Only a bounded, escaped terminal preview and typed metadata cross the queue.
#[derive(Clone, Default)]
struct Summary {
    preview: Option<String>,
    label: &'static str,
    fields: [(&'static str, u64); 10],
    len: usize,
}

impl Summary {
    fn add(&mut self, key: &'static str, n: u64) {
        if let Some(slot) = self.fields.get_mut(self.len) {
            *slot = (key, n);
            self.len += 1;
        }
    }
    fn numbers(&mut self, v: &Value, keys: &[&'static str]) {
        for &k in keys {
            if let Some(n) = v[k].as_u64() {
                self.add(k, n);
            }
        }
    }
    fn bytes(&mut self, v: &Value, key: &str, label: &'static str) {
        if let Some(s) = v[key].as_str() {
            self.add(label, s.len() as u64);
        }
    }
    fn counts(&mut self, v: &Value, keys: &[&'static str]) {
        for &k in keys {
            if let Some(a) = v[k].as_array() {
                self.add(k, a.len() as u64);
            }
        }
    }
    fn number(&self, key: &str) -> Option<u64> {
        self.fields[..self.len]
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, n)| *n)
    }
}

enum Phase {
    Received,
    Ok(Duration),
    Error(Duration),
    Exit(Duration),
}
struct Line {
    at: SystemTime,
    id: usize,
    op: &'static str,
    phase: Phase,
    summary: Summary,
}

pub(super) struct Console {
    level: Level,
    previews: bool,
    tx: SyncSender<Line>,
    pending: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    sequence: AtomicUsize,
    salt: RandomState,
}

fn operation(name: &str) -> &'static str {
    [
        FILE_OPERATIONS,
        PROCESS_OPERATIONS,
        SEARCH_OPERATIONS,
        STARTUP_OPERATIONS,
        BROWSER_OPERATIONS,
        crate::mcp::OPERATIONS,
        &[
            "device_info",
            "get_operation_status",
            "get_agent_update",
            "update_agent",
        ],
    ]
    .into_iter()
    .flatten()
    .copied()
    .find(|&op| op == name)
    .unwrap_or("unknown")
}

impl Console {
    #[cfg(test)]
    pub(super) fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn open() -> Option<Arc<Self>> {
        let level = crate::cli::level();
        if level == Level::Quiet {
            return None;
        }
        // Do not hold Rust's global stderr lock while a slow pipe is blocked.
        #[cfg(unix)]
        let out = {
            use std::os::fd::AsFd;
            std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned().ok()?)
        };
        #[cfg(not(unix))]
        let out = std::io::stderr();
        use std::io::IsTerminal;
        let tty = std::io::stderr().is_terminal();
        let color = tty
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var_os("TERM").is_none_or(|t| t != "dumb");
        Self::writer(
            level,
            out,
            tty,
            color,
            std::env::var_os("RDH_ACTIVITY_PREVIEWS").is_some_and(|v| v == "1"),
        )
    }

    #[cfg(test)]
    pub(super) fn with_writer(level: Level, out: impl Write + Send + 'static) -> Option<Arc<Self>> {
        Self::writer(level, out, true, false, true)
    }
    fn writer(
        level: Level,
        mut out: impl Write + Send + 'static,
        tty: bool,
        color: bool,
        previews: bool,
    ) -> Option<Arc<Self>> {
        let (tx, rx) = mpsc::sync_channel::<Line>(CAPACITY);
        let pending = Arc::new(AtomicUsize::new(0));
        let queued = pending.clone();
        let dropped = Arc::new(AtomicUsize::new(0));
        let lost = dropped.clone();
        std::thread::Builder::new()
            .name("rdh-activity".into())
            .spawn(move || {
                let mut jobs = render::Jobs::default();
                let mut row = String::with_capacity(384);

                while let Ok(line) = rx.recv() {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    let missed = lost.swap(0, Ordering::Relaxed);
                    if missed > 0
                        && writeln!(out, "[rdh] {missed} activity events dropped").is_err()
                    {
                        break;
                    }
                    let mut write_line = |line: &Line, task: Option<&render::Task>| {
                        render::render(&mut row, line, task, tty, color, level);
                        out.write_all(row.as_bytes())
                    };
                    if jobs.observe(line, &mut write_line).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Arc::new(Self {
            level,
            previews,
            tx,
            pending,
            dropped,
            sequence: AtomicUsize::new(1),
            salt: RandomState::new(),
        }))
    }

    pub(super) fn process_exit(self: &Arc<Self>, v: &Value, elapsed: Duration) {
        let call = Call {
            console: self.clone(),
            id: 0,
            op: "process_exit",
            start: Instant::now(),
            input: Summary::default(),
        };
        if call.available() {
            let mut out = Summary::default();
            call.result(&mut out, v, 0.0);
            call.emit(Phase::Exit(elapsed), out);
        }
    }

    pub(super) fn begin(self: &Arc<Self>, name: &str, p: &Value, message: &Value) -> Call {
        let op = operation(name);
        let mut call = Call {
            console: self.clone(),
            id: if self.level == Level::Normal {
                0
            } else {
                self.sequence.fetch_add(1, Ordering::Relaxed)
            },
            op,
            start: Instant::now(),
            input: Summary::default(),
        };
        if self.level == Level::Normal && POLLS.contains(&op) {
            // Successful polls never enqueue a line. Keep only the task key for errors.
            match op {
                "read_process" => self.reference(&mut call.input, p, "job_id", "job_id_ref"),
                "get_search_results" => {
                    self.reference(&mut call.input, p, "search_id", "search_id_ref")
                }
                _ => {}
            }
        } else if call.available() {
            let mut summary = Summary::default();
            self.input(&mut summary, op, p);
            if self.level == Level::Debug {
                summary.numbers(message, &["execution_budget_ms"]);
                summary.add("receipt", message.get("operation_receipt").is_some() as u64);
                summary.add("cluster", message.get("cluster").is_some() as u64);
            }
            if self.level == Level::Normal {
                call.input = summary;
            } else {
                if matches!(op, "start_process" | "start_search") {
                    call.input.preview = summary.preview.clone();
                }
                for key in ["job_id_ref", "search_id_ref"] {
                    if let Some(n) = summary.number(key) {
                        call.input.add(key, n);
                    }
                }
                call.emit(Phase::Received, summary);
            }
        }
        call
    }

    fn reference(&self, out: &mut Summary, v: &Value, key: &str, label: &'static str) {
        if let Some(s) = v[key].as_str().filter(|s| s.len() <= 4096) {
            out.add(label, self.salt.hash_one(s));
        }
    }

    fn input(&self, out: &mut Summary, op: &str, p: &Value) {
        if self.previews
            && (FILE_OPERATIONS.contains(&op)
                || crate::mcp::OPERATIONS.contains(&op)
                || BROWSER_OPERATIONS.contains(&op)
                || op == "start_search"
                || op == "start_process")
        {
            out.preview = preview::describe(op, p);
        }
        match op {
            "write_file" => out.bytes(p, "content", "content_bytes"),
            "edit_file" => {
                out.bytes(p, "old_text", "old_bytes");
                out.bytes(p, "new_text", "new_bytes");
            }
            "write_process_stdin" | "read_process" | "terminate_process" => {
                self.reference(out, p, "job_id", "job_id_ref");
                if op == "write_process_stdin" {
                    out.bytes(p, "text", "input_bytes");
                }
            }
            "get_search_results" | "stop_search" => {
                self.reference(out, p, "search_id", "search_id_ref")
            }
            "read_multiple_files" => out.counts(p, &["paths", "files"]),
            "browser_do" => out.counts(p, &["steps"]),
            "start_process" if self.level != Level::Normal => {
                out.bytes(p, "command", "command_bytes")
            }
            _ => {}
        }
        if self.level != Level::Normal {
            out.numbers(p, &["limit", "offset", "timeout_seconds", "max_depth"]);
            out.add("fields", p.as_object().map_or(0, |m| m.len()) as u64);
        }
    }
}

pub(super) struct Call {
    console: Arc<Console>,
    id: usize,
    op: &'static str,
    start: Instant,
    input: Summary,
}

impl Call {
    // A stale high estimate can only suppress one display event. Capacity
    // is enforced by try_send even when several producers race.
    fn available(&self) -> bool {
        if self.console.pending.load(Ordering::Relaxed) >= CAPACITY {
            self.console.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }
    fn emit(&self, phase: Phase, summary: Summary) {
        self.console.pending.fetch_add(1, Ordering::Relaxed);
        if self
            .console
            .tx
            .try_send(Line {
                at: SystemTime::now(),
                id: self.id,
                op: self.op,
                phase,
                summary,
            })
            .is_err()
        {
            self.console.pending.fetch_sub(1, Ordering::Relaxed);
            self.console.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn failed(&self, error: &super::Failure) {
        let message = &error.message;
        if error.code == "agent_error"
            && FILE_OPERATIONS.contains(&self.op)
            && message.starts_with("File operation failed: ")
            && let Some(n) = message
                .rsplit_once("(os error ")
                .and_then(|(_, tail)| tail.strip_suffix(')'))
                .and_then(|v| v.parse::<i32>().ok())
        {
            match std::io::Error::from_raw_os_error(n).kind() {
                std::io::ErrorKind::NotFound => return self.failure("file_not_found"),
                std::io::ErrorKind::PermissionDenied => return self.failure("permission_denied"),
                _ => {}
            }
        }
        self.failure(&error.code);
    }
    pub(super) fn failure(&self, code: &str) {
        if !self.available() {
            return;
        }
        let label = [
            "file_not_found",
            "permission_denied",
            "policy_denied",
            "policy_root_readonly",
            "policy_operation_denied",
            "policy_parameters_invalid",
            "policy_path_protected",
            "audit_write_failed",
            "operation_timeout",
            "operation_busy",
            "operation_unavailable",
            "operation_capacity",
            "operation_conflict",
            "browser_unauthorized",
            "invalid_params",
            "invalid_request",
            "file_exists",
            "file_hash_conflict",
            "cluster_connection_stale",
            "audit_unavailable",
            "result_too_large",
            "update_unavailable",
            "agent_error",
        ]
        .into_iter()
        .find(|&v| v == code)
        .unwrap_or("operation_failed");
        self.emit(
            Phase::Error(self.start.elapsed()),
            Summary {
                label,
                ..self.input.clone()
            },
        );
    }

    pub(super) fn success(mut self, v: &Value, execution_ms: f64) {
        if self.console.level == Level::Normal && POLLS.contains(&self.op) {
            return;
        }
        if !self.available() {
            return;
        }
        let mut out = std::mem::take(&mut self.input);
        self.result(&mut out, v, execution_ms);
        self.emit(Phase::Ok(self.start.elapsed()), out);
    }
    fn result(&self, out: &mut Summary, v: &Value, execution_ms: f64) {
        let state = v["status"]
            .as_str()
            .or_else(|| v["state"].as_str())
            .or_else(|| v["execution_state"].as_str());
        out.label = [
            "running",
            "queued",
            "exited",
            "terminated",
            "timed_out",
            "failed",
            "succeeded",
            "unknown",
            "not_sent",
            "completed",
            "stopped",
            "updated",
            "current",
            "downloading",
            "checking",
            "switching",
        ]
        .into_iter()
        .find(|&x| Some(x) == state)
        .unwrap_or("");
        // Browser steps may fail inside a successful RPC envelope.
        if self.op == "browser_do" && v["failed"].is_object() {
            out.label = "failed";
            out.numbers(&v["failed"], &["step"]);
            if let Some(code) = v["failed"]["code"].as_str().filter(|code| {
                code.len() <= 80
                    && code.starts_with("browser_")
                    && code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            }) {
                let preview = out.preview.get_or_insert_with(String::new);
                if !preview.is_empty() {
                    preview.push_str("  ");
                }
                preview.push_str(code);
            }
        }
        if self.op == "device_info" {
            let os = match std::env::consts::OS {
                "linux" => "Linux",
                "macos" => "macOS",
                "windows" => "Windows",
                other => other,
            };
            out.preview = Some(format!("{os} {}", std::env::consts::ARCH));
        }
        if self.console.level == Level::Normal {
            match self.op {
                "list_directory" => out.counts(v, &["entries"]),
                "list_processes" => out.counts(v, &["jobs"]),
                "list_searches" => out.counts(v, &["searches"]),
                "search_files" => out.counts(v, &["matches"]),
                _ => {}
            }
            if matches!(self.op, "process_exit" | "start_process") {
                self.console.reference(out, v, "job_id", "job_id_ref");
                out.numbers(v, &["exit_code"]);
            } else if self.op == "start_search" {
                self.console.reference(out, v, "search_id", "search_id_ref");
            }
        } else {
            out.numbers(
                v,
                &[
                    "size_bytes",
                    "exit_code",
                    "total",
                    "sent",
                    "width",
                    "height",
                ],
            );
            out.counts(
                v,
                &["entries", "files", "results", "jobs", "searches", "matches"],
            );
            if out.number("job_id_ref").is_none() {
                self.console.reference(out, v, "job_id", "job_id_ref");
            }
            if out.number("search_id_ref").is_none() {
                self.console.reference(out, v, "search_id", "search_id_ref");
            }
            out.bytes(v, "output", "output_bytes");
            out.bytes(v, "content", "content_bytes");
        }
        for key in ["truncated", "output_truncated", "cleanup_pending", "failed"] {
            if v[key] == true {
                out.add(key, 1);
            }
        }
        if self.console.level != Level::Normal {
            out.numbers(v, &["pid", "offset", "next_offset", "visited", "skipped"]);
        }
        if self.console.level == Level::Debug {
            if self.op != "process_exit" {
                out.add("execution_us", (execution_ms * 1000.0) as u64);
            }
            out.add("fields", v.as_object().map_or(0, |m| m.len()) as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Capture {
        fn until(&self, needle: &str) -> String {
            let end = Instant::now() + Duration::from_secs(4);
            loop {
                let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
                if text.contains(needle) {
                    return text;
                }
                assert!(Instant::now() < end, "{text}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_previews_and_background_completion() {
        for tty in [true, false] {
            let capture = Capture::default();
            let c = Console::writer(Level::Normal, capture.clone(), tty, tty, true).unwrap();
            let p = json!({"root":"work","command":"sleep 0.6 && cat demo.txt"});
            let job = json!({"job_id":"opaque-id","status":"exited","exit_code":0});
            c.begin("start_process", &p, &Value::Null)
                .success(&json!({"job_id":"opaque-id","status":"running"}), 0.5);
            c.process_exit(&job, Duration::from_millis(640));
            c.process_exit(&job, Duration::from_millis(640));
            c.begin("start_process", &p, &Value::Null)
                .success(&job, 1.0);
            c.begin(
                "read_file",
                &json!({"root":"work","path":"文档说明.md"}),
                &Value::Null,
            )
            .failure("operation_timeout");
            let text = capture.until("operation_timeout");
            assert!(text.contains("work:/文档说明.md"));
            assert!(text.contains("sleep 0.6 && cat demo.txt"));
            assert_eq!(text.contains("\x1b["), tty);
            assert_eq!(text.matches("640.00ms").count(), 1);
            assert_eq!(text.matches("(exit 0)").count(), 1);
            assert!(!text.contains("opaque-id"));
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn concurrent_jobs_and_early_completion() {
        let capture = Capture::default();
        let c = Console::with_writer(Level::Normal, capture.clone()).unwrap();
        let start = |key, cmd| {
            c.begin(
                "start_process",
                &json!({"root":"work","command":cmd}),
                &Value::Null,
            )
            .success(&json!({"job_id":key,"status":"running"}), 0.1)
        };
        let finish = |key| {
            c.process_exit(
                &json!({"job_id":key,"status":"exited","exit_code":0}),
                Duration::from_secs(2),
            )
        };
        start("a", "sleep 2");
        finish("b");
        start("b", "curl private-marker");
        finish("a");
        let text = capture.until("[1] sleep 2  (exit 0)");
        assert_eq!(text.lines().count(), 4);
        assert_eq!(text.matches("[2] curl private-marker").count(), 2);
        assert_eq!(text.matches("2.00s").count(), 2);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn summaries_and_task_ids_survive_out_of_order_replies() {
        for level in [Level::Normal, Level::Verbose, Level::Debug] {
            let cap = Capture::default();
            let c = Console::with_writer(level, cap.clone()).unwrap();
            let call = |name, p: Value, v: Value| c.begin(name, &p, &Value::Null).success(&v, 0.5);
            let job = json!({"job_id":"j"});
            let search = json!({"search_id":"s"});
            call(
                "start_process",
                json!({"command":"cat"}),
                json!({"job_id":"j","status":"running"}),
            );
            call("write_process_stdin", job.clone(), json!({"sent":3}));
            c.process_exit(
                &json!({"job_id":"j","status":"terminated"}),
                Duration::from_secs(2),
            );
            call("terminate_process", job, json!({"status":"terminated"}));
            call(
                "start_search",
                json!({"root":"work","query":"中文\n词"}),
                search.clone(),
            );
            call("stop_search", search, json!({}));
            call("list_processes", json!({}), json!({"jobs":[{},{}]}));
            call(
                "list_directory",
                json!({"root":"work"}),
                json!({"entries":[{}]}),
            );
            call("list_searches", json!({}), json!({"searches":[]}));
            let text = cap.until("(0 searches)");
            for pattern in [
                "process  stdin      [1] cat",
                "process  exit       [1] cat",
                "process  terminate  [1] cat",
                "search  stop       [1] work:/ \"中文\\n词\"",
                "(2 processes)",
                "(1 entry)",
            ] {
                assert!(text.contains(pattern), "{text}");
            }
            assert_eq!(text.contains("#0001 exit"), level != Level::Normal);
        }
    }

    #[test]
    fn browser_step_error_in_success_envelope() {
        let cap = Capture::default();
        let c = Console::with_writer(Level::Normal, cap.clone()).unwrap();
        c.begin(
            "browser_do",
            &json!({"steps":[{"click":"r1"}]}),
            &Value::Null,
        )
        .success(
            &json!({"failed":{"step":1,"code":"browser_stale_reference"},"text":"page-body"}),
            0.5,
        );
        let row = cap.until("(failed)");
        assert!(row.contains("click \"r1\"  browser_stale_reference  step=1"));
        assert!(!row.contains("page-body"));
    }

    #[test]
    fn private_previews_are_opt_in_even_in_debug() {
        for level in [Level::Normal, Level::Verbose, Level::Debug] {
            let cap = Capture::default();
            let c = Console::writer(level, cap.clone(), true, false, false).unwrap();
            let p = json!({"path":"private-marker","root":"private-marker","command":"echo private-marker","steps":[{"open":"https://private-marker"}],"query":"private-marker"});
            for op in ["read_file", "start_process", "start_search", "browser_do"] {
                c.begin(op, &p, &Value::Null).success(&json!({}), 1.);
            }
            c.begin("device_info", &Value::Null, &Value::Null)
                .failure("operation_timeout");
            assert!(!cap.until("operation_timeout").contains("private-marker"));
        }
    }
    #[test]
    fn tty_escapes_controls_and_omits_payloads_at_every_level() {
        let secret = "private-marker\x1b[2J\r\n";
        let params = json!({"path":"private.txt\n","root":"work","cwd":"dir","command":"cat .env\x1b[2J\r\n","text":secret,"content":secret,"job_id":secret,"steps":[{"type":secret}],"query":secret,"url":secret,"execution_budget_ms":secret});
        let result = json!({"output":secret,"content":secret,"status":secret,"error":secret,"job_id":secret,"state":secret,"size_bytes":secret});
        for level in [Level::Normal, Level::Verbose, Level::Debug] {
            let cap = Capture::default();
            let c = Console::with_writer(level, cap.clone()).unwrap();
            for op in [
                "start_process",
                "write_process_stdin",
                "read_file",
                "browser_do",
                "write_file",
                secret,
            ] {
                c.begin(op, &params, &params).success(&result, 0.6);
            }
            c.begin("device_info", &params, &params).failure(secret);
            let text = cap.until("operation_failed");
            assert!(!text.contains("private-marker") && !text.contains(['\x1b', '\r']));
            assert_eq!(
                text.lines().count(),
                if level == Level::Normal { 7 } else { 14 }
            );
            assert!(text.contains("unknown"));
            assert_eq!(text.contains("execution_us="), level == Level::Debug);
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn poll_success_is_silent_and_errors_remain_visible() {
        let cap = Capture::default();
        let c = Console::with_writer(Level::Normal, cap.clone()).unwrap();
        for _ in 0..8 {
            c.begin("read_process", &Value::Null, &Value::Null)
                .success(&Value::Null, 0.1);
        }
        c.begin("read_process", &Value::Null, &Value::Null)
            .failure("operation_busy");
        let lines = cap.until("operation_busy");
        assert!(lines.contains("operation_busy"));
        assert_eq!(lines.lines().count(), 1);
    }

    #[test]
    #[ignore = "manual optimized producer microbenchmark"]
    fn activity_producer_cost() {
        use std::hint::black_box;
        for level in [Level::Quiet, Level::Normal, Level::Debug] {
            let c = (level != Level::Quiet)
                .then(|| Console::with_writer(level, std::io::sink()).unwrap());
            for bytes in [64, 1024 * 1024] {
                let p = json!({"root":"work","path":"src/project.rs","content":"x".repeat(bytes)});
                let result = json!({"size_bytes":bytes,"content":"y".repeat(bytes)});
                let mut samples = Vec::new();
                for _ in 0..1000 {
                    if let Some(c) = &c {
                        while c.pending.load(Ordering::Relaxed) > 32 {
                            std::thread::yield_now();
                        }
                    }
                    let start = Instant::now();
                    for _ in 0..32 {
                        if let Some(console) = black_box(&c) {
                            console
                                .begin("write_file", black_box(&p), &Value::Null)
                                .success(black_box(&result), 0.3);
                        }
                    }
                    samples.push(start.elapsed().as_nanos() / 32);
                }
                samples.sort_unstable();
                if let Some(c) = &c {
                    assert_eq!(c.dropped(), 0);
                }
                eprintln!(
                    "{level:?} bytes={bytes} ns/pair median={} p95={} line_size={}",
                    samples[500],
                    samples[950],
                    std::mem::size_of::<Line>()
                );
            }
        }
    }
}
