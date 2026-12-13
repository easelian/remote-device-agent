//! Best-effort terminal display. Only bounded, already redacted summaries
//! cross the channel. Audit persistence and transport never wait for this sink.
use super::{
    BROWSER_OPERATIONS, FILE_OPERATIONS, PROCESS_OPERATIONS, SEARCH_OPERATIONS, STARTUP_OPERATIONS,
};
use crate::cli::Level;
use serde_json::Value;
use std::{
    fmt::{self, Write as _},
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

// No owned strings, JSON values or payload slices in an event. The writer
// alone renders the row. An unknown field cannot become printable by accident.
#[derive(Default)]
struct Summary {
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
}
impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.label.is_empty() {
            write!(f, " {}", self.label)?;
        }
        for &(key, n) in &self.fields[..self.len] {
            if let Some(k) = key.strip_suffix("_ref") {
                write!(f, " {k}=@{n:08x}")?;
            } else {
                write!(f, " {key}={n}")?;
            }
        }
        Ok(())
    }
}

enum Phase {
    Received,
    Ok(Duration),
    Error(Duration),
    Poll,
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
    tx: SyncSender<Line>,
    pending: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    sequence: AtomicUsize,
    salt: RandomState,
    polls: Arc<[AtomicUsize; POLLS.len()]>,
}

fn operation(name: &str) -> &'static str {
    [
        FILE_OPERATIONS,
        PROCESS_OPERATIONS,
        SEARCH_OPERATIONS,
        STARTUP_OPERATIONS,
        BROWSER_OPERATIONS,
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

fn timestamp(at: SystemTime) -> impl fmt::Display {
    let ms = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let (hour, min, sec, frac) = (
        ms / 3600000 % 24,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000,
    );
    fmt::from_fn(move |f| write!(f, "{:02}:{:02}:{:02}.{:03}Z", hour, min, sec, frac))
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
        Self::with_writer(level, out)
    }

    pub(super) fn with_writer(
        level: Level,
        mut out: impl Write + Send + 'static,
    ) -> Option<Arc<Self>> {
        let (tx, rx) = mpsc::sync_channel::<Line>(CAPACITY);
        let pending = Arc::new(AtomicUsize::new(0));
        let queued = pending.clone();
        let dropped = Arc::new(AtomicUsize::new(0));
        let lost = dropped.clone();
        let polls = Arc::new([const { AtomicUsize::new(0) }; POLLS.len()]);
        let counts = polls.clone();
        std::thread::Builder::new()
            .name("rdh-activity".into())
            .spawn(move || {
                let mut row = String::with_capacity(384);

                let mut flush = None::<Instant>;
                loop {
                    if flush.is_some_and(|at| Instant::now() >= at) {
                        for (op, counter) in POLLS.iter().zip(counts.iter()) {
                            let count = counter.swap(0, Ordering::Relaxed);
                            if count != 0
                                && writeln!(
                                    out,
                                    "[{}] {op} ok ×{}",
                                    timestamp(SystemTime::now()),
                                    count
                                )
                                .is_err()
                            {
                                return;
                            }
                        }
                        flush = None;
                    }
                    let line = if let Some(at) = flush {
                        match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(line) => line,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(_) => break,
                        }
                    } else if let Ok(line) = rx.recv() {
                        line
                    } else {
                        break;
                    };
                    queued.fetch_sub(1, Ordering::Relaxed);
                    let missed = lost.swap(0, Ordering::Relaxed);
                    if missed > 0
                        && writeln!(out, "[rdh] {missed} activity events dropped").is_err()
                    {
                        break;
                    }
                    // A full queue can absorb a wakeup. Its next drained entry
                    // also arms the timer if a poll count is pending.
                    if flush.is_none() && counts.iter().any(|n| n.load(Ordering::Relaxed) != 0) {
                        flush = Some(Instant::now() + Duration::from_secs(1));
                    }
                    row.clear();
                    let _ = write!(row, "[{}] #{:04} {} ", timestamp(line.at), line.id, line.op);
                    match line.phase {
                        Phase::Received => row.push_str("→ received"),
                        Phase::Ok(d) => {
                            let _ = write!(row, "← ok {:.2}ms", d.as_secs_f64() * 1000.0);
                        }
                        Phase::Error(d) => {
                            let _ = write!(row, "← error {:.2}ms", d.as_secs_f64() * 1000.0);
                        }
                        Phase::Poll => continue,
                    }
                    let _ = writeln!(row, "{}", line.summary);
                    if out.write_all(row.as_bytes()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Arc::new(Self {
            level,
            tx,
            pending,
            polls,
            dropped,
            sequence: AtomicUsize::new(1),
            salt: RandomState::new(),
        }))
    }

    pub(super) fn begin(self: &Arc<Self>, name: &str, p: &Value, message: &Value) -> Call {
        let op = operation(name);
        let call = Call {
            console: self.clone(),
            id: self.sequence.fetch_add(1, Ordering::Relaxed),
            op,
            start: Instant::now(),
            poll: POLLS
                .iter()
                .position(|&s| s == op)
                .filter(|_| self.level == Level::Normal),
        };
        if call.poll.is_none() && call.available() {
            let mut summary = Summary::default();
            self.input(&mut summary, op, p);
            if self.level == Level::Debug {
                summary.numbers(message, &["execution_budget_ms"]);
                summary.add("receipt", message.get("operation_receipt").is_some() as u64);
                summary.add("cluster", message.get("cluster").is_some() as u64);
            }
            call.emit(Phase::Received, summary);
        }
        call
    }

    fn reference(&self, out: &mut Summary, v: &Value, key: &str, label: &'static str) {
        if let Some(s) = v[key].as_str().filter(|s| s.len() <= 4096) {
            out.add(label, self.salt.hash_one(s) & 0xffff_ffff);
        }
    }

    fn input(&self, out: &mut Summary, op: &str, p: &Value) {
        if FILE_OPERATIONS.contains(&op) || op == "start_search" || op == "start_process" {
            self.reference(out, p, "root", "root_ref");
            self.reference(out, p, "path", "path_ref");
        }
        match op {
            "move_file" => {
                self.reference(out, p, "source", "source_ref");
                self.reference(out, p, "destination", "destination_ref");
            }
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
            "start_process" => {
                self.reference(out, p, "cwd", "cwd_ref");
                let Some(command) = p["command"].as_str() else {
                    return;
                };
                let mut words = command.as_bytes()[..command.len().min(96)]
                    .split(|b| b.is_ascii_whitespace())
                    .filter(|s| !s.is_empty());
                let program = match words.next().unwrap_or_default() {
                    b"git" => match words.next() {
                        Some(b"status") => "git status",
                        Some(b"diff") => "git diff",
                        Some(b"log") => "git log",
                        _ => "git",
                    },
                    b"ls" => "ls",
                    b"cat" => "cat",
                    b"pwd" => "pwd",
                    b"cargo" => "cargo",
                    b"cmake" => "cmake",
                    b"make" => "make",
                    b"python3" => "python3",
                    b"curl" => "curl",
                    _ => "[hidden]",
                };
                out.label = program;
                out.add("command_bytes", command.len() as u64);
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
    poll: Option<usize>,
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

    pub(super) fn failure(&self, code: &str) {
        if !self.available() {
            return;
        }
        let label = [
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
                ..Summary::default()
            },
        );
    }

    pub(super) fn success(&self, v: &Value, execution_ms: f64) {
        if !self.available() {
            return;
        }
        let mut out = Summary::default();
        if let Some(i) = self.poll {
            // Only the first success per operation wakes the writer.
            if self.console.polls[i].fetch_add(1, Ordering::Relaxed) == 0 {
                self.emit(Phase::Poll, out);
            }
            return;
        }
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
        self.console.reference(&mut out, v, "job_id", "job_id_ref");
        self.console
            .reference(&mut out, v, "search_id", "search_id_ref");
        out.bytes(v, "output", "output_bytes");
        out.bytes(v, "content", "content_bytes");
        for key in ["truncated", "output_truncated", "cleanup_pending", "failed"] {
            if v[key] == true {
                out.add(key, 1);
            }
        }
        if self.console.level != Level::Normal {
            out.numbers(v, &["offset", "next_offset", "visited", "skipped"]);
        }
        if self.console.level == Level::Debug {
            out.add("execution_us", (execution_ms * 1000.0) as u64);
            out.add("fields", v.as_object().map_or(0, |m| m.len()) as u64);
        }
        self.emit(Phase::Ok(self.start.elapsed()), out);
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
    #[test]
    fn no_untrusted_text_reaches_any_level() {
        let secret = "private-marker\x1b[2J\r\n";
        let params = json!({"path":secret,"root":secret,"cwd":secret,"command":format!("git status {secret}"),"text":secret,"content":secret,"job_id":secret,"steps":[{"type":secret}],"query":secret,"url":secret,"execution_budget_ms":secret});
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
            assert_eq!(text.lines().count(), 14);
            assert!(text.contains("#0006 unknown") && text.contains("output_bytes="));
            assert_eq!(text.contains("execution_us="), level == Level::Debug);
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn poll_success_is_coalesced_and_errors_remain_visible() {
        let cap = Capture::default();
        let c = Console::with_writer(Level::Normal, cap.clone()).unwrap();
        for _ in 0..8 {
            c.begin("read_process", &Value::Null, &Value::Null)
                .success(&Value::Null, 0.1);
        }
        c.begin("read_process", &Value::Null, &Value::Null)
            .failure("operation_busy");
        let lines = cap.until("read_process ok ×8");
        assert!(lines.contains("operation_busy"));
        assert_eq!(lines.lines().count(), 2);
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
