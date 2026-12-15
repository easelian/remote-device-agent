//! A wakeup is a hint. The private files are always authoritative.
use super::TICK;
use std::{path::Path, time::Duration};
use tokio::time::{Instant, sleep_until};

pub(crate) struct Changes {
    deadline: Instant,
    #[cfg(target_os = "linux")]
    path: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    watch: Option<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>>,
    #[cfg(target_os = "linux")]
    backstop: Duration,
}

impl Changes {
    pub(super) fn new(_dir: &Path, _backstop: Duration) -> Self {
        Self {
            deadline: Instant::now(),
            #[cfg(target_os = "linux")]
            path: _dir.join("command"),
            #[cfg(target_os = "linux")]
            watch: None,
            #[cfg(target_os = "linux")]
            backstop: _backstop,
        }
    }

    pub(crate) fn session() -> Self {
        Self::new(
            super::slot()
                .ok()
                .flatten()
                .as_deref()
                .unwrap_or(Path::new("")),
            Duration::from_secs(5),
        )
    }

    pub(crate) fn retry(&mut self) {
        self.deadline = Instant::now() + TICK;
    }

    pub(crate) async fn changed(&mut self) {
        // Keep an absolute deadline across cancelled select branches. A busy
        // WebSocket cannot indefinitely delay a pending drain or a lost event.
        #[cfg(target_os = "linux")]
        if let Some(watch) = self.watch.as_ref() {
            tokio::select! {
                _ = watch.readable() => {},
                _ = sleep_until(self.deadline) => {},
            }
        } else {
            sleep_until(self.deadline).await;
        }
        #[cfg(not(target_os = "linux"))]
        sleep_until(self.deadline).await;

        // Arm before the caller reads, including the first read. Reopening
        // discards the whole queue, including overflow or a moved directory.
        self.retry();
        #[cfg(target_os = "linux")]
        {
            self.watch = crate::binding::watch_directory(&self.path).ok();
            if self.watch.is_some() {
                self.deadline = Instant::now() + self.backstop;
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    use tokio::time::timeout;

    #[tokio::test]
    async fn independent_readers_rescan_and_rearm_after_directory_move() {
        let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
        fs::create_dir(&root).unwrap();
        let dir = root.join("slot");
        fs::create_dir(&dir).unwrap();
        let mut a = Changes::new(&dir, Duration::from_secs(5));
        let mut b = Changes::new(&dir, Duration::from_secs(5));
        fs::write(dir.join("command"), "before").unwrap();
        a.changed().await;
        b.changed().await;
        assert!(a.watch.is_some());
        assert!(timeout(TICK * 2, a.changed()).await.is_err());
        fs::write(root.join("temp"), "pause").unwrap();
        fs::rename(root.join("temp"), dir.join("command")).unwrap();
        let limit = Duration::from_secs(1);
        timeout(limit, a.changed()).await.unwrap();
        timeout(limit, b.changed()).await.unwrap();
        fs::rename(&dir, root.join("retired")).unwrap();
        fs::create_dir(&dir).unwrap();
        timeout(limit, a.changed()).await.unwrap();
        fs::hard_link(
            dir.parent().unwrap().join("retired/command"),
            dir.join("request"),
        )
        .unwrap();
        timeout(limit, a.changed()).await.unwrap();
        fs::remove_file(dir.join("request")).unwrap();
        timeout(limit, a.changed()).await.unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
