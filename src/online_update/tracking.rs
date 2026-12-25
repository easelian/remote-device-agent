//! The admission file is never renamed. No lock spans a download or handover.
use super::*;
use std::fs::File;

pub(super) fn lock(root: &Path, deadline: Instant) -> Result<File> {
    let path = root.join("admission");
    let until = deadline.min(Instant::now() + Duration::from_secs(2));
    while Instant::now() < until {
        let file = match storage::open_private_file(&path, true) {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                storage::create_private_file(&path)
            }
            other => other,
        };
        match file {
            Ok(file) => match file.try_lock() {
                Ok(()) if Instant::now() < until => return Ok(file),
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            },
            Err(Error::Io(e))
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    || (cfg!(windows) && e.raw_os_error() == Some(32)) => {}
            Err(e) => return Err(e),
        }
        std::thread::sleep(
            Duration::from_millis(10).min(until.saturating_duration_since(Instant::now())),
        );
    }
    Err(Error::message("Update admission busy. Retry shortly."))
}
pub(super) fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

pub(super) fn pending(v: &Value) -> bool {
    matches!(
        v["state"].as_str(),
        Some("downloading" | "checking" | "switching")
    )
}

pub(super) fn owner() -> Result<Value> {
    Ok(
        json!({"pid":std::process::id(),"birth":crate::process_identity::current()?,"launcher":launcher_executable()?}),
    )
}
pub(super) fn live(parent: &Value) -> Result<bool> {
    let Some(pid) = parent["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) else {
        return Ok(false);
    };
    let Some(birth) = parent["birth"].as_str() else {
        return Ok(false);
    };
    crate::process_identity::running(pid, birth)
}

pub(super) fn public(status: &Value) -> Value {
    let mut result = json!({});
    for key in [
        "id",
        "state",
        "version",
        "stage",
        "outcome",
        "reason",
        "os_error",
        "source",
        "bytes",
        "total",
        "elapsed_ms",
        "offline",
    ] {
        if !status[key].is_null() {
            result[key] = status[key].clone();
        }
    }
    result
}

fn matches_task(v: &Value, id: &str, parent: &Value) -> bool {
    v["id"] == id && v["owner"] == *parent
}

pub(super) fn recent(root: &Path, id: &str, parent: &Value) -> Option<Value> {
    read(&root.join("recent"))
        .ok()
        .flatten()
        .and_then(|v| {
            v.as_array()?
                .iter()
                .find(|v| matches_task(v, id, parent))
                .cloned()
        })
        .or_else(|| {
            read(&root.join("last-result"))
                .ok()
                .flatten()
                .filter(|v| matches_task(v, id, parent))
        })
}

// A durable terminal record wins over a stale phase after a failed rename.
pub(super) fn current(root: &Path) -> Result<Option<Value>> {
    let s = read(&root.join("status"))?;
    if let Some(v) = &s
        && pending(v)
        && let Some(id) = v["id"].as_str()
        && let Some(result) = recent(root, id, &v["owner"])
    {
        return Ok(Some(result));
    }
    Ok(s)
}

pub(super) fn finish(root: &Path, status: &Value) -> Result<()> {
    let history = root.join("recent");
    let mut list = read(&history)
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    list.retain(|v| v["id"] != status["id"] || v["owner"] != status["owner"]);
    list.truncate(7);
    list.insert(0, status.clone());
    if let Err(e) = put(&history, &Value::Array(list)) {
        eprintln!("Cannot retain update result: {e}");
    }
    if let Err(e) = put(&root.join("status"), status) {
        let _ = put(&root.join("last-result"), status);
        return Err(e);
    }
    Ok(())
}

pub(super) fn reason(error: &Error) -> &'static str {
    match error {
        Error::Io(e) => match e.kind() {
            std::io::ErrorKind::PermissionDenied => "permission denied",
            std::io::ErrorKind::StorageFull => "disk full",
            std::io::ErrorKind::ReadOnlyFilesystem => "read-only filesystem",
            std::io::ErrorKind::TimedOut => "timeout",
            _ => "file or network I/O error",
        },
        Error::Json(_) => "invalid update metadata",
        Error::Message(s) if s.contains("checksum") || s.contains("digest") => {
            "checksum verification failed"
        }
        Error::Message(s) if s.contains("proxy") => "check HTTPS proxy settings in the launcher",
        Error::Message(s) if s.contains("ACL") => "private storage permission check failed",
        Error::Message(s) if s.contains("Binding changed") => "binding changed",
        Error::Message(s) if s.contains("busy") || s.contains("unacknowledged") => {
            "Agent busy or operations unacknowledged"
        }
        Error::Message(s) if s.contains("timed out") || s.contains("Timed out") => "timeout",
        Error::Message(s) if s.contains("downgrade") => "downgrade refused",
        Error::Message(s) if s.contains("worker exited") => "worker exited",
        Error::Message(s) if s.contains("stopping") => "Agent stopping",
        Error::Message(s) if s.contains("connection changed") || s.contains("outage") => {
            "Core connection changed"
        }
        _ => "update could not complete",
    }
}

pub(crate) struct Progress<'a> {
    pub root: &'a Path,
    pub id: &'a str,
    pub offline: bool,
    pub owner: &'a Value,
    pub summary: std::sync::OnceLock<String>,
    pub(super) switches: std::sync::Mutex<Vec<String>>,
}
impl Progress<'_> {
    pub(crate) fn publish(&self, mut v: Value) -> Result<()> {
        v["id"] = json!(self.id);
        v["offline"] = json!(self.offline);
        v["owner"] = self.owner.clone();
        self.annotate(&mut v);
        put(&self.root.join("status"), &v)
    }

    // A fast fallback can finish between two CLI reads. Carry its explanation
    // in the existing private status, without additional writes or wakeups.
    pub(crate) fn switched(&self, line: String) {
        if let Ok(mut log) = self.switches.lock()
            && log.len() < 8
        {
            log.push(line);
        }
    }

    pub(super) fn annotate(&self, v: &mut Value) {
        if let Some(summary) = self.summary.get() {
            v["download_summary"] = json!(summary);
        }
        if let Ok(log) = self.switches.lock()
            && !log.is_empty()
        {
            v["switches"] = json!(*log);
        }
    }
    pub(crate) fn report(
        &self,
        stage: &str,
        source: &str,
        version: &str,
        progress: Option<(usize, usize, Duration)>,
    ) {
        let mut v = json!({"state":"downloading","stage":stage,"source":source,"version":version});
        if let Some((bytes, total, elapsed)) = progress {
            v["bytes"] = json!(bytes);
            v["total"] = json!(total);
            v["elapsed_ms"] = json!(elapsed.as_millis() as u64);
        }
        let _ = self.publish(v);
    }
}

pub(super) async fn follow(
    root: &Path,
    initial: Value,
    parent: &Value,
    queue: Option<&Path>,
) -> Result<()> {
    let id = initial["id"]
        .as_str()
        .ok_or_else(|| Error::message("Missing update ID"))?
        .to_owned();
    let mut status = initial;
    let mut last = Value::Null;
    let start = Instant::now();
    let mut changed = start;
    let mut warned = false;
    let mut checked = start;
    loop {
        let state = status["state"].as_str().unwrap_or("");
        let version = status["version"].as_str().unwrap_or("unknown");
        if status["state"] != last["state"]
            || status["stage"] != last["stage"]
            || status["source"] != last["source"]
            || status["bytes"] != last["bytes"]
            || status["switches"] != last["switches"]
        {
            changed = Instant::now();
            warned = false;
            if let Some(log) = status["switches"].as_array() {
                let seen = last["switches"].as_array().map_or(0, Vec::len);
                for line in log.iter().skip(seen).filter_map(Value::as_str) {
                    println!("{line}");
                }
            }
            if let Some(line) = status["download_summary"].as_str()
                && last["download_summary"].is_null()
            {
                println!("{line}");
            }
            match state {
                "queued" => println!("Requested Agent update."),
                "downloading" => {
                    let source = status["source"].as_str().unwrap_or("GitHub");
                    match status["stage"].as_str() {
                        Some("download") => {
                            let bytes = status["bytes"].as_u64().unwrap_or(0) as usize;
                            let total = status["total"].as_u64().unwrap_or(0) as usize;
                            let elapsed =
                                Duration::from_millis(status["elapsed_ms"].as_u64().unwrap_or(0));
                            println!(
                                "{source}  {version}  {}",
                                self_update::progress_line(bytes, total, elapsed)
                            );
                        }
                        Some("verification") => {
                            println!("Verifying SHA-256 and Agent version {version}...")
                        }
                        Some("checksum") => {
                            println!("Fetching checksums for {version} from {source}...")
                        }
                        _ => println!("Checking {source} for updates..."),
                    }
                }
                "checking" if status["offline"] == true => {
                    println!("Verifying Agent {version} locally...")
                }
                "checking" => println!("Verifying Agent {version} with Core..."),
                "switching" => println!("Waiting for Agent {version} to take over..."),
                "current" => {
                    println!("Running Agent {version} is up to date.");
                    return Ok(());
                }
                "installed-local" => {
                    println!(
                        "Installed Agent {version}. Local startup verified. Core connection not confirmed."
                    );
                    return Ok(());
                }
                "updated" => {
                    println!("Installed and running Agent {version}.");
                    return Ok(());
                }
                "failed" | "interrupted" => {
                    let stage = status["stage"].as_str().unwrap_or("handover");
                    let reason = status["reason"].as_str().unwrap_or("check the Agent log");
                    let code = status["os_error"]
                        .as_i64()
                        .map(|n| format!(" ({})", std::io::Error::from_raw_os_error(n as i32)))
                        .unwrap_or_default();
                    let recovery = match status["outcome"].as_str() {
                        Some("installed-unconfirmed") => {
                            return Err(Error::message(format!(
                                "Agent {version} installed. Activation not confirmed. Check {} doctor.",
                                crate::COMMAND
                            )));
                        }
                        Some("rolled-back") => format!(" Previous Agent {version} resumed."),
                        Some("recovery-failed") => " Recovery failed. Restart the Agent.".into(),
                        Some("still-running") => format!(" Agent {version} is still running."),
                        _ => String::new(),
                    };
                    return Err(Error::message(format!(
                        "Update {state} during {stage}: {reason}{code}.{recovery}"
                    )));
                }
                _ => return Err(Error::message("Unknown Agent update state")),
            }
            last = status.clone();
        }
        if start.elapsed() >= Duration::from_secs(900) {
            return Err(Error::message(
                "Stopped waiting after 15 minutes. Update may continue. Run update again to follow it.",
            ));
        }
        if !warned && changed.elapsed() >= Duration::from_secs(30) {
            eprintln!("No progress for 30s. Still waiting for the launcher...");
            warned = true;
        }
        sleep(TICK).await;
        let queued = state == "queued"
            && queue.is_some_and(|dir| {
                read(&dir.join("request"))
                    .ok()
                    .flatten()
                    .is_some_and(|v| v == id || v["id"] == id)
            });
        let latest = current(root)?.unwrap_or_default();
        if matches_task(&latest, &id, parent) || (latest["id"] == id && latest["owner"].is_null()) {
            status = latest;
            if !pending(&status) {
                continue;
            }
        } else if !queued && (state != "queued" || changed.elapsed() > Duration::from_secs(2)) {
            if let Some(result) = recent(root, &id, parent) {
                status = result;
                continue;
            }
            return Err(Error::message(
                "Update result unavailable. Check the installed and running versions with doctor.",
            ));
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            if !live(parent)? {
                return Err(Error::message(
                    "Launcher exited during update. Check doctor before retrying.",
                ));
            }
            checked = Instant::now();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
            directory(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn switching_notices_survive_terminal_status_and_stay_local() {
        let root = Fixture::new();
        let progress = Progress {
            root: &root.0,
            id: "update",
            offline: false,
            owner: &Value::Null,
            summary: Default::default(),
            switches: Default::default(),
        };
        progress.switched("Switching route".into());
        progress.publish(json!({"state":"downloading"})).unwrap();
        let first = read(&root.0.join("status")).unwrap().unwrap();
        assert_eq!(first["switches"], json!(["Switching route"]));
        progress.switched("Trying mirror".into());
        let mut done = json!({"state":"updated"});
        progress.annotate(&mut done);
        assert_eq!(
            done["switches"],
            json!(["Switching route", "Trying mirror"])
        );
        assert_eq!(public(&done), json!({"state":"updated"}));
    }

    #[test]
    fn terminal_record_wins_after_status_replace_failure() {
        let root = Fixture::new();
        let identity = owner().unwrap();
        let done = json!({"owner":identity,"id":"same","state":"updated","version":"2.0.0"});
        let stale = json!({"owner":identity,"id":"same","state":"switching","sha256":"internal"});
        put(&root.0.join("status"), &stale).unwrap();
        let mut other = done.clone();
        other["owner"]["birth"] = json!("other");
        put(&root.0.join("recent"), &json!([other])).unwrap();
        assert_eq!(current(&root.0).unwrap().unwrap(), stale);
        put(&root.0.join("recent"), &json!([done])).unwrap();
        assert_eq!(current(&root.0).unwrap().unwrap(), done);
        assert_eq!(public(&stale), json!({"id":"same","state":"switching"}));
        fs::remove_file(root.0.join("recent")).unwrap();
        put(&root.0.join("last-result"), &done).unwrap();
        assert_eq!(current(&root.0).unwrap().unwrap(), done);
    }

    #[test]
    fn admission_excludes_other_writers_and_history_is_bounded() {
        let root = Fixture::new();
        let guard = lock(&root.0, deadline()).unwrap();
        assert!(lock(&root.0, Instant::now() + Duration::from_millis(30)).is_err());
        drop(guard);
        let _next = lock(&root.0, deadline()).unwrap();
        let identity = owner().unwrap();
        for i in 0..10 {
            finish(
                &root.0,
                &json!({"owner":identity,"id":i.to_string(),"state":"updated"}),
            )
            .unwrap();
        }
        assert!(recent(&root.0, "1", &identity).is_none());
        assert!(recent(&root.0, "2", &identity).is_some());
        assert!(recent(&root.0, "9", &identity).is_some());
    }

    #[tokio::test]
    async fn pending_queue_survives_slow_consumption_and_result_replacement() {
        let root = Fixture::new();
        let identity = owner().unwrap();
        put(&root.0.join("request"), &json!("old")).unwrap();
        let delayed = async {
            sleep(Duration::from_millis(2350)).await;
            let _guard = lock(&root.0, deadline()).unwrap();
            finish(
                &root.0,
                &json!({"owner":identity,"id":"old","state":"updated","version":"2.0.0"}),
            )
            .unwrap();
            binding::remove_private(&root.0.join("request")).unwrap();
            finish(
                &root.0,
                &json!({"owner":identity,"id":"new","state":"failed"}),
            )
            .unwrap();
        };
        let wait = follow(
            &root.0,
            json!({"id":"old","state":"queued"}),
            &identity,
            Some(&root.0),
        );
        let (result, ()) = tokio::join!(wait, delayed);
        result.unwrap();
    }
}
