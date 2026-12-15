//! The foreground PID owns the launcher lock throughout an update. A bound
//! Linux installation can run the first worker in that same process.
use super::{Error, Path, PathBuf, Result, watch};
use std::sync::Mutex;
use tokio::process::Child;

static LOCAL_SLOT: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(super) fn local_slot() -> Option<PathBuf> {
    LOCAL_SLOT.lock().unwrap().clone()
}

struct Registration;
impl Drop for Registration {
    fn drop(&mut self) {
        *LOCAL_SLOT.lock().unwrap() = None;
    }
}

pub(super) enum Owner {
    Child(Box<Child>),
    Local {
        task: tokio::task::JoinHandle<Result<()>>,
        stop: watch::Sender<bool>,
    },
}

impl Owner {
    pub(super) fn local(dir: &Path) -> Result<Self> {
        let mut current = LOCAL_SLOT.lock().unwrap();
        if current.is_some() {
            return Err(Error::message("A local worker already owns this process"));
        }
        let dir = dir.to_owned();
        *current = Some(dir.clone());
        let registration = Registration;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let _registration = registration;
            super::worker(&dir, rx, None).await
        });
        Ok(Self::Local { task, stop })
    }

    pub(super) fn pid(&self) -> Option<u32> {
        match self {
            Self::Child(child) => child.id(),
            Self::Local { task, .. } => (!task.is_finished()).then(std::process::id),
        }
    }

    pub(super) fn finished(&mut self) -> Result<bool> {
        match self {
            Self::Child(child) => Ok(child.try_wait()?.is_some()),
            Self::Local { task, .. } => Ok(task.is_finished()),
        }
    }

    pub(super) async fn wait(&mut self) -> Result<()> {
        match self {
            Self::Child(child) => {
                if child.wait().await?.success() {
                    Ok(())
                } else {
                    Err(Error::message("Agent worker failed"))
                }
            }
            Self::Local { task, .. } => task
                .await
                .map_err(|e| Error::message(format!("Local Agent task failed: {e}")))?,
        }
    }
}
