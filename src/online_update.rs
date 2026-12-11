//! A stable launcher owns the child processes. Only the device's current worker
//! receives management commands. A candidate cannot publish an installed version.
use crate::{
    binding,
    config::DeviceConfig,
    error::{Error, Result},
    network::Network,
    storage,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::watch,
    time::sleep,
};

const SLOT: &str = "RDH_WORKER_SLOT";
const TICK: Duration = Duration::from_millis(200);
fn root() -> Result<PathBuf> {
    Ok(binding::sidecar(
        &binding::prepare_options(false)?.config,
        ".updates",
    ))
}
fn read(path: &Path) -> Result<Option<Value>> {
    binding::read_optional(path)?
        .map(|b| serde_json::from_slice(&b).map_err(Into::into))
        .transpose()
}
fn put(path: &Path, v: &Value) -> Result<()> {
    storage::write_private_replace(path, &serde_json::to_vec(v)?)
}
fn directory(path: &Path) -> Result<()> {
    storage::ensure_parent(path)?;
    match storage::create_private_dir(path) {
        Ok(_) => Ok(()),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            storage::private_metadata(path, true).map(|_| ())
        }
        Err(e) => Err(e),
    }
}
fn slot() -> Result<Option<PathBuf>> {
    let Some(id) = std::env::var_os(SLOT) else {
        return Ok(None);
    };
    let id = id
        .to_str()
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| Error::message("Invalid worker identity"))?;
    let path = root()?.join(id);
    storage::private_metadata(&path, true)?;
    Ok(Some(path))
}
pub(crate) fn launcher_executable() -> Result<PathBuf> {
    if let Some(dir) = slot()? {
        let parent =
            read(&dir.join("parent"))?.ok_or_else(|| Error::message("Missing launcher"))?;
        let path = parent["launcher"]
            .as_str()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| Error::message("Invalid launcher executable"))?;
        return Ok(path);
    }
    Ok(std::env::current_exe()?.canonicalize()?)
}
pub(crate) fn managed() -> bool {
    std::env::var_os(SLOT).is_some()
}
pub(crate) fn update_status(id: Option<&str>) -> Result<Value> {
    let dir =
        slot()?.ok_or_else(|| Error::message("Online updates require the managed launcher"))?;
    let root = dir.parent().unwrap();
    let status = read(&root.join("status"))?.unwrap_or_else(|| json!({"state":"idle"}));
    if let Some(id) = id {
        if !crate::cluster::identifier(id) {
            return Err(Error::message("Invalid update ID"));
        }
        if status["id"] == id {
            return Ok(status);
        }
        if matches!(
            status["state"].as_str(),
            Some("downloading" | "checking" | "switching")
        ) {
            return Ok(status);
        }
        let file = dir.join("request");
        match storage::write_private_new(&file, &serde_json::to_vec(&json!(id))?) {
            Ok(()) => {}
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        return Ok(json!({"state":"queued","id":read(&file)?.unwrap_or(json!(id))}));
    }
    Ok(status)
}

struct Worker {
    child: Child,
    dir: PathBuf,
}
impl Worker {
    fn spawn(root: &Path, image: &Path, trial: bool) -> Result<Self> {
        let id = crate::random::hex_token::<16>()?;
        let dir = root.join(&id);
        directory(&dir)?;
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":crate::process_identity::current()?,"trial":trial,"launcher":std::env::current_exe()?.canonicalize()?}),
        )?;
        let child = Command::new(image)
            .env(SLOT, id)
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self { dir, child })
    }
    fn command(&self, cmd: &str) -> Result<()> {
        put(&self.dir.join("command"), &json!(cmd))
    }
    async fn state(&mut self, expected: &str, limit: Duration) -> Result<()> {
        let until = Instant::now() + limit;
        loop {
            if self.child.try_wait()?.is_some() {
                return Err(Error::message("Update worker exited"));
            }
            if read(&self.dir.join("state"))?
                .as_ref()
                .and_then(Value::as_str)
                == Some(expected)
            {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err(Error::message(format!(
                    "Timed out waiting for worker to become {expected}"
                )));
            }
            sleep(TICK).await;
        }
    }
    async fn stop(&mut self) -> Result<()> {
        self.command("stop")?;
        if tokio::time::timeout(Duration::from_secs(12), self.child.wait())
            .await
            .is_err()
        {
            self.child.kill().await?;
        }
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

async fn probe() -> Result<()> {
    let options = binding::prepare_options(false)?;
    let cfg = DeviceConfig::read(&options.config)?;
    let policy = crate::policy::Policy::load(&options.config, &cfg)?;
    policy.ensure_sandbox_supported()?;
    let discovery = cfg
        .discovery_url
        .as_deref()
        .ok_or_else(|| Error::message("This binding does not use a Core"))?;
    let network = Network::from_env()?;
    let instance = crate::random::hex_token::<16>()?;
    let attempt = crate::random::hex_token::<16>()?;
    let request = crate::cluster::AssignmentRequest {
        device_id: &cfg.device_id,
        instance_id: &instance,
        attempt_id: &attempt,
        failed_assignment_id: None,
        previous_connection: None,
    };
    let assignment = network
        .assign(discovery, &cfg.token, &request)
        .await
        .map_err(|_| Error::message("Candidate could not reach discovery"))?;
    // A fresh ticket and WebSocket upgrade exercise the candidate's own TLS
    // and Core route. No hello is sent, so the old connection stays active.
    let socket = network
        .websocket_at(
            &assignment.target(discovery)?,
            assignment.connect_ip,
            &cfg.device_id,
            &assignment.access_ticket,
        )
        .await
        .map_err(|_| Error::message("Candidate could not reach Core"))?;
    drop(socket);
    Ok(())
}
async fn worker(dir: &Path, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let parent =
        read(&dir.join("parent"))?.ok_or_else(|| Error::message("Missing launcher identity"))?;
    let pid = parent["pid"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::message("Invalid launcher identity"))?;
    let birth = parent["birth"].as_str().unwrap_or("");
    let command = || -> Result<String> {
        if !crate::process_identity::running(pid, birth)? {
            return Ok("stop".into());
        }
        Ok(read(&dir.join("command"))?
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default())
    };
    if parent["trial"] == true {
        tokio::time::timeout(Duration::from_secs(25), probe())
            .await
            .map_err(|_| Error::message("Candidate Core probe timed out"))??;
        put(&dir.join("state"), &json!("prepared"))?;
        loop {
            match command()?.as_str() {
                "start" => break,
                "stop" => return Ok(()),
                _ => {}
            };
            if *shutdown.borrow() {
                return Ok(());
            }
            sleep(TICK).await;
        }
    }
    loop {
        let opts = binding::prepare_options(true)?;
        let (stop, rx) = watch::channel(false);
        let launch = crate::app::launch(opts, rx, stop.clone());
        tokio::pin!(launch);
        let mut suspend = false;
        loop {
            tokio::select! {
                result=&mut launch=>{result?;break;}
                _=shutdown.changed()=>{let _=stop.send(true);(&mut launch).await?;return Ok(());}
                _=sleep(TICK)=>{
                    match command()?.as_str(){
                        "stop"=>{let _=stop.send(true);(&mut launch).await?;return Ok(());}
                        "pause"=>{
                            // The session loop performs its final idle check
                            // on the thread serializing admission of new work.
                            if read(&dir.join("state"))?.as_ref().and_then(Value::as_str)==Some("drained"){suspend=true;let _=stop.send(true);}
                        }
                        _=>{}
                    }
                }
            }
        }
        if !suspend {
            return Ok(());
        }
        put(&dir.join("state"), &json!("paused"))?;
        loop {
            match command()?.as_str() {
                "resume" => {
                    put(&dir.join("state"), &json!("resuming"))?;
                    break;
                }
                "stop" => return Ok(()),
                _ => {}
            };
            if *shutdown.borrow() {
                return Ok(());
            }
            sleep(TICK).await;
        }
    }
}
pub(crate) fn pause_requested() -> Result<bool> {
    let Some(dir) = slot()? else { return Ok(false) };
    Ok(read(&dir.join("command"))?.as_ref().and_then(Value::as_str) == Some("pause"))
}
pub(crate) fn report(state: &str) -> Result<()> {
    if let Some(dir) = slot()? {
        put(&dir.join("state"), &json!(state))?;
    }
    Ok(())
}

fn selected(root: &Path) -> Result<(PathBuf, String)> {
    let base = std::env::current_exe()?.canonicalize()?;
    let original = env!("CARGO_PKG_VERSION");
    let Some(record) = read(&root.join("selected"))? else {
        return Ok((base, original.into()));
    };
    let version = record["version"].as_str().unwrap_or("");
    if crate::update::compare_versions(version, original)? != std::cmp::Ordering::Greater {
        return Ok((base, original.into()));
    }
    let name = record["file"]
        .as_str()
        .ok_or_else(|| Error::message("Invalid installed update"))?;
    let path = Path::new(name);
    if path.file_name() != Some(path.as_os_str()) || !name.starts_with(&format!("rdh-{version}-")) {
        return Err(Error::message("Invalid installed image name"));
    }
    let image = root.join(name);
    storage::private_metadata(&image, false)?;
    Ok((image, version.into()))
}

async fn switch(
    root: &Path,
    old: &mut Worker,
    image: &Path,
    version: &str,
    id: &str,
) -> Result<Worker> {
    let mut next = Worker::spawn(root, image, true)?;
    let mut pausing = false;
    let attempt = async {
        next.state("prepared", Duration::from_secs(30)).await?;
        put(
            &root.join("status"),
            &json!({"state":"switching","id":id,"version":version}),
        )?;
        pausing = true;
        old.command("pause")?;
        old.state("paused", Duration::from_secs(20)).await?;
        next.command("start")?;
        next.state("active", Duration::from_secs(60)).await?;
        // Corroborate the fresh candidate's active acknowledgement with the
        // profile-lock owner's PID, its process birth and the actual Core fence.
        let cfg = binding::prepare_options(false)?.config;
        let instance = read(&binding::sidecar(&cfg, ".instance.json"))?
            .ok_or_else(|| Error::message("Missing active worker"))?;
        let status = &instance["status"];
        let pid = next
            .child
            .id()
            .ok_or_else(|| Error::message("Candidate exited"))?;
        if instance["pid"] != pid
            || !crate::process_identity::running(pid, instance["started"].as_str().unwrap_or(""))?
            || status["state"] != "active"
            || status["version"] != version
            || !status["connection"].is_object()
            || status["connection"]["instance_id"] != status["instance_id"]
            || status["connection"]["device_id"] != status["device_id"]
        {
            return Err(Error::message("Candidate has not taken ownership on Core"));
        }
        put(
            &root.join("selected"),
            &json!({"file":image.file_name(),"version":version}),
        )?;
        Ok::<_, Error>(())
    }
    .await;
    if let Err(error) = attempt {
        let stopped = next.stop().await;
        if pausing {
            old.command("resume")?;
            old.state("active", Duration::from_secs(65)).await?;
        }
        stopped?;
        return Err(error);
    }
    // The committed worker remains active even if reaping the old one takes time.
    if let Err(e) = old.stop().await {
        eprintln!("Retiring old Agent: {e}");
    }
    Ok(next)
}

pub async fn launch(mut shutdown: watch::Receiver<bool>) -> Result<()> {
    if let Some(dir) = slot()? {
        return worker(&dir, shutdown).await;
    }
    let config = binding::prepare_options(false)?.config;
    // Direct Gateway bindings have no Core takeover acknowledgement. Preserve
    // their foreground process and existing local update lifecycle.
    if DeviceConfig::read(&config).is_ok_and(|cfg| cfg.discovery_url.is_none()) {
        let (stop, rx) = watch::channel(false);
        let task = crate::app::launch(binding::prepare_options(true)?, rx, stop.clone());
        tokio::pin!(task);
        return tokio::select! {
            result = &mut task => result,
            _ = shutdown.changed() => { let _ = stop.send(true); task.await }
        };
    }
    let root = root()?;
    directory(&root)?;
    let supervisor = binding::sidecar(&config, ".launcher");
    let _lock = match binding::acquire(std::slice::from_ref(&supervisor)) {
        Ok(lock) => lock,
        Err(e) => {
            if binding::report_existing(&config)? {
                return Ok(());
            }
            return Err(e);
        }
    };
    let (image, mut version) = selected(&root)?;
    if let Some(previous) = read(&root.join("status"))?
        && matches!(
            previous["state"].as_str(),
            Some("downloading" | "checking" | "switching")
        )
    {
        let state = if previous["version"] == version {
            "updated"
        } else {
            "interrupted"
        };
        put(
            &root.join("status"),
            &json!({"state":state,"id":previous["id"],"version":version}),
        )?;
    }
    let mut active = Worker::spawn(&root, &image, false)?;
    loop {
        tokio::select! {
            _=shutdown.changed()=>{active.stop().await?;return Ok(());}
            status=active.child.wait()=>{return if status?.success(){Ok(())}else{Err(Error::message("Agent worker failed"))};}
            _=sleep(TICK)=>{}
        }
        let request = active.dir.join("request");
        let Some(wanted) = read(&request)? else {
            continue;
        };
        let id = wanted
            .as_str()
            .filter(|s| crate::cluster::identifier(s))
            .ok_or_else(|| Error::message("Invalid update request"))?;
        put(
            &root.join("status"),
            &json!({"state":"downloading","id":id}),
        )?;
        binding::remove_private(&request)?;
        let operation = async {
            let Some((target, image)) = crate::self_update::prepare_online(&root, &version).await?
            else {
                return Ok("current");
            };
            put(
                &root.join("status"),
                &json!({"state":"checking","id":id,"version":target}),
            )?;
            match switch(&root, &mut active, &image, &target, id).await {
                Ok(next) => {
                    active = next;
                    version = target;
                    Ok("updated")
                }
                Err(e) => {
                    let _ = fs::remove_file(image);
                    Err(e)
                }
            }
        };
        let outcome = tokio::select! {result=operation=>result,_=shutdown.changed()=>{active.stop().await?;return Ok(());}};
        let status = match outcome {
            Ok(state) => json!({"id":id,"state":state,"version":version}),
            Err(error) => {
                eprintln!("Online Agent update failed: {error}");
                json!({"id":id,"state":"failed","version":version})
            }
        };
        put(&root.join("status"), &status)?;
    }
}
