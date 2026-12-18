use super::*;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::watch;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    pid: u32,
    started: String,
    nonce: String,
    status: Value,
}

pub(super) fn instance_process(config: &Path) -> Result<Option<(u32, String)>> {
    read_optional(&sidecar(config, ".instance.json"))?
        .map(|raw| {
            let value: Instance = serde_json::from_slice(&raw)?;
            if value.nonce.len() != 32 {
                return Err(Error::message("Invalid Agent instance record"));
            }
            Ok((value.pid, value.started))
        })
        .transpose()
}

pub(crate) fn active_nonce(config: &Path) -> Result<Option<String>> {
    let Some(raw) = read_optional(&sidecar(config, ".instance.json"))? else {
        return Ok(None);
    };
    let instance: Instance = serde_json::from_slice(&raw)?;
    Ok(
        crate::process_identity::running(instance.pid, &instance.started)?
            .then_some(instance.nonce),
    )
}

pub(crate) fn active(config: &Path) -> Result<Option<(u32, Value)>> {
    let Some(raw) = read_optional(&sidecar(config, ".instance.json"))? else {
        return Ok(None);
    };
    let value: Instance = serde_json::from_slice(&raw)?;
    Ok(crate::process_identity::running(value.pid, &value.started)?
        .then_some((value.pid, value.status)))
}

pub(super) fn report_existing(config: &Path) -> Result<bool> {
    let Some((pid, status)) = active(config)? else {
        return Ok(false);
    };
    let version = status["version"].as_str().unwrap_or("unknown");
    let state = status["state"].as_str().unwrap_or("unknown");
    println!("Agent is already running (PID {pid}, version {version}, {state}).");
    if crate::cli::verbose() {
        println!("{}", serde_json::to_string_pretty(&status)?);
    }
    Ok(true)
}

pub(crate) struct Running {
    path: PathBuf,
    nonce: String,
    started: String,
    pub(crate) changes: std::sync::Arc<tokio::sync::Notify>,
    watcher: tokio::task::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
pub(crate) fn watch_directory(
    config: &Path,
) -> std::io::Result<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>> {
    use std::ffi::CString;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let parent = config
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = CString::new(parent.as_os_str().as_bytes())?;
    // SAFETY: on success the new descriptor belongs to this caller.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mask = libc::IN_ONLYDIR
        | libc::IN_CREATE
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVED_TO
        | libc::IN_ATTRIB
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;
    // SAFETY: the descriptor and NUL-terminated path remain live throughout the call.
    if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), directory.as_ptr(), mask) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the AsyncFd becomes the sole owner of this stable descriptor.
    unsafe { tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
        .map_err(io::Error::from)
}

async fn watch_unbind(
    config: PathBuf,
    stop: watch::Sender<bool>,
    changes_hint: std::sync::Arc<tokio::sync::Notify>,
) {
    #[cfg(not(target_os = "linux"))]
    let mut next_hint = tokio::time::Instant::now();
    // Install the watch before checking the durable marker, including on rearm.
    #[cfg(target_os = "linux")]
    let mut changes = watch_directory(&config).ok();
    loop {
        match pending_unbind(&config) {
            Ok(false) => {}
            Ok(true) => break,
            Err(error) => {
                eprintln!("Cannot inspect unbind state; stopping Agent: {error}");
                break;
            }
        }
        // Share the existing private-directory watch with the MCP control path.
        #[cfg(target_os = "linux")]
        changes_hint.notify_one();
        #[cfg(not(target_os = "linux"))]
        if tokio::time::Instant::now() >= next_hint {
            changes_hint.notify_one();
            next_hint = tokio::time::Instant::now() + Duration::from_millis(250);
        }
        #[cfg(target_os = "linux")]
        if let Some(fd) = &changes {
            // Recheck the path periodically as well. A remote filesystem or a
            // renamed ancestor can change what the path names without a local event.
            let event = tokio::time::timeout(Duration::from_secs(1), async {
                fd.readable().await.map(drop)
            })
            .await;
            match event {
                Err(_) => continue,
                Ok(Ok(())) => {
                    // Rearming discards the old event queue. The marker check
                    // above also covers queue overflow and directory replacement.
                    changes = watch_directory(&config).ok();
                    continue;
                }
                Ok(Err(_)) => changes = None,
            }
        }
        // Platforms or filesystems without a usable watch retain polling.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = stop.send(true);
}

impl Running {
    pub fn start(config: &Path, stop: watch::Sender<bool>) -> Result<Self> {
        let path = sidecar(config, ".instance.json");
        let nonce = crate::random::hex_token::<16>()?;
        let started = crate::process_identity::current()?;
        storage::write_private_replace(
            &path,
            &serde_json::to_vec(&Instance {
                pid: std::process::id(),
                started: started.clone(),
                nonce: nonce.clone(),
                status: json!({"state":"starting"}),
            })?,
        )?;
        let changes = std::sync::Arc::new(tokio::sync::Notify::new());
        let watcher = tokio::spawn(watch_unbind(config.to_path_buf(), stop, changes.clone()));
        Ok(Self {
            path,
            nonce,
            started,
            changes,
            watcher,
        })
    }

    pub(crate) fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn status(&self, status: Value) -> Result<()> {
        storage::write_private_replace(
            &self.path,
            &serde_json::to_vec(&Instance {
                pid: std::process::id(),
                started: self.started.clone(),
                nonce: self.nonce.clone(),
                status,
            })?,
        )
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.watcher.abort();
        if let Ok(Some(raw)) = read_optional(&self.path)
            && serde_json::from_slice::<Instance>(&raw)
                .is_ok_and(|record| record.nonce == self.nonce)
        {
            let _ = remove_private(&self.path);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[tokio::test]
    async fn observes_an_atomic_unbind_marker_and_one_published_before_startup() {
        let directory = std::env::temp_dir().join(format!(
            "rdh-unbind-watch-{}",
            crate::random::hex_token::<16>().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let config = directory.join("config.json");
        let notification = watch_directory(&config).unwrap();
        let (stop, mut receiver) = watch::channel(false);
        let task = tokio::spawn(watch_unbind(config.clone(), stop, Default::default()));
        tokio::task::yield_now().await;

        request_unbind(&config).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), notification.readable())
            .await
            .unwrap()
            .unwrap();
        drop(event);
        tokio::time::timeout(Duration::from_secs(2), receiver.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*receiver.borrow());
        task.await.unwrap();

        let (stop, receiver) = watch::channel(false);
        watch_unbind(config, stop, Default::default()).await;
        assert!(*receiver.borrow());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
