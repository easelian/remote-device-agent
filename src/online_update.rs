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
use sha2::{Digest, Sha256};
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
    slot_status(&dir, id)
}
fn slot_status(dir: &Path, id: Option<&str>) -> Result<Value> {
    let root = dir.parent().unwrap();
    let failure = read(&dir.join("failed"))?;
    let status = if let Some(last) = failure {
        last
    } else {
        read(&root.join("status"))?.unwrap_or_else(|| json!({"state":"idle"}))
    };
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
        binding::remove_private(&dir.join("failed"))?;
        match storage::write_private_new(&file, &serde_json::to_vec(&json!(id))?) {
            Ok(()) => {}
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        return Ok(json!({"state":"queued","id":read(&file)?.unwrap_or(json!(id))}));
    }
    Ok(status)
}

// Older launchers already publish a private directory per worker. Do not
// guess from the newest entry: a crashed worker can leave its slot behind.
fn active_slot(root: &Path) -> Result<PathBuf> {
    storage::private_metadata(root, true)?;
    let mut found = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let dir = entry.path();
        storage::private_metadata(&dir, true)?;
        if read(&dir.join("state"))?.as_ref().and_then(Value::as_str) != Some("active") {
            continue;
        }
        let Some(parent) = read(&dir.join("parent"))? else {
            continue;
        };
        let (Some(pid), Some(birth)) = (
            parent["pid"].as_u64().and_then(|n| u32::try_from(n).ok()),
            parent["birth"].as_str(),
        ) else {
            continue;
        };
        if !crate::process_identity::running(pid, birth)? {
            continue;
        }
        if found.replace(dir).is_some() {
            return Err(Error::message(
                "Multiple active Agent workers. Retry after handover.",
            ));
        }
    }
    found.ok_or_else(|| {
        Error::message(
            "No active update launcher. Reconnect or stop the Agent to update the installation.",
        )
    })
}

pub(crate) async fn request_local(config: &Path) -> Result<()> {
    let root = binding::sidecar(config, ".updates");
    let dir = active_slot(&root)?;
    let id = crate::random::hex_token::<16>()?;
    let initial = slot_status(&dir, Some(&id))?;
    // A web or second CLI request may already own the pending update.
    let request = initial["id"]
        .as_str()
        .ok_or_else(|| Error::message("Missing Agent update ID"))?;
    let mut last = String::new();
    let mut missing_since = None;
    let mut status = initial.clone();
    let until = tokio::time::Instant::now() + Duration::from_secs(300);
    loop {
        let state = status["state"].as_str().unwrap_or("");
        if state != last {
            let version = status["version"].as_str().unwrap_or("unknown");
            match state {
                "queued" => println!("Requested online Agent update."),
                "downloading" => {
                    println!("Checking for a newer Agent and downloading if available...")
                }
                "checking" => println!("Verifying Agent {version} with Core..."),
                "switching" => println!("Waiting for Agent {version} to take over..."),
                "current" => {
                    println!("Running Agent {version} is up to date.");
                    return Ok(());
                }
                "updated" => {
                    println!(
                        "Running Agent updated to {version}. The installed launcher is unchanged."
                    );
                    return Ok(());
                }
                "failed" | "interrupted" => {
                    return Err(Error::message(format!(
                        "Online Agent update {state}. Check the running Agent log."
                    )));
                }
                _ => return Err(Error::message("Unknown Agent update state")),
            }
            last = state.to_owned();
        }
        if tokio::time::Instant::now() >= until {
            return Err(Error::message(
                "Timed out waiting for the launcher. The update may still finish. Check the device page.",
            ));
        }
        sleep(TICK).await;
        // The old worker directory is removed on successful handover.
        // Only the status with the accepted request ID can confirm completion.
        let latest = slot_status(&dir, None)?;
        if latest["id"] == request {
            status = latest;
            continue;
        }
        // Consuming the request and publishing "downloading" are two
        // separate filesystem operations. Allow a brief gap between them.
        if last == "queued" {
            if dir.join("request").exists() {
                continue;
            }
            let since = missing_since.get_or_insert_with(Instant::now);
            if since.elapsed() < Duration::from_secs(2) {
                continue;
            }
        }
        return Err(Error::message(
            "The update status changed. Check the device page for the running version.",
        ));
    }
}

struct Worker {
    image: PathBuf,
    child: Child,
    dir: PathBuf,
}
impl Worker {
    fn spawn(root: &Path, image: &Path, trial: bool, trace: Option<&Path>) -> Result<Self> {
        let id = crate::random::hex_token::<16>()?;
        let dir = root.join(&id);
        directory(&dir)?;
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":crate::process_identity::current()?,"trial":trial,"launcher":std::env::current_exe()?.canonicalize()?}),
        )?;
        let mut command = Command::new(image);
        if let Some(path) = trace {
            // During takeover two workers can coexist. Never share a file.
            let mut name = path.as_os_str().to_owned();
            if trial {
                name.push(format!(".{id}.jsonl"));
            }
            command.arg("--trace").arg(name);
        }
        let child = command
            .env("RDH_LOG_LEVEL", crate::cli::level().name())
            .env("RDH_VERBOSE", if crate::cli::verbose() { "1" } else { "0" })
            .env(SLOT, id)
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self {
            dir,
            child,
            image: image.to_owned(),
        })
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
        match tokio::time::timeout(Duration::from_secs(12), self.child.wait()).await {
            Ok(status) => {
                status?;
            }
            Err(_) => self.child.kill().await?,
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
async fn worker(
    dir: &Path,
    mut shutdown: watch::Receiver<bool>,
    trace: Option<crate::trace::Trace>,
) -> Result<()> {
    let parent =
        read(&dir.join("parent"))?.ok_or_else(|| Error::message("Missing launcher identity"))?;
    let pid = parent["pid"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| Error::message("Invalid launcher identity"))?;
    let birth = parent["birth"].as_str().unwrap_or("");
    let mut command_error = false;
    let mut command = || -> Result<String> {
        if !crate::process_identity::running(pid, birth)? {
            return Ok("stop".into());
        }
        // The launcher identity check above remains authoritative. A broken
        // command file alone must not tear down the running session.
        match read(&dir.join("command")) {
            Ok(value) => {
                command_error = false;
                Ok(value
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default())
            }
            Err(error) => {
                if !command_error {
                    eprintln!("Cannot read Agent update command; retrying: {error}");
                    command_error = true;
                }
                Ok(String::new())
            }
        }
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
        let launch = crate::app::launch_with_trace(opts, rx, stop.clone(), trace.clone());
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
                            if matches!(read(&dir.join("state")), Ok(Some(state)) if state == "drained"){suspend=true;let _=stop.send(true);}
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

fn image_digest(path: &Path) -> Result<String> {
    storage::private_metadata(path, false)?;
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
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
    if path.file_name() != Some(path.as_os_str())
        || !name.starts_with(&format!("{}-{version}-", crate::COMMAND))
    {
        return Err(Error::message("Invalid installed image name"));
    }
    let image = root.join(name);
    let digest = image_digest(&image)?;
    // Legacy selection records can omit sha256. Verify it whenever present.
    if record.get("sha256").is_some_and(|value| value != &digest) {
        return Err(Error::message("Installed Agent image checksum mismatch"));
    }
    Ok((image, version.into()))
}

// Run under the launcher lock, after committing the selection and reaping
// the old worker. Only names generated by prepare_online belong to this cache.
fn prune_images(root: &Path, current: &Path, previous: &Path) -> Result<()> {
    let launcher = std::env::current_exe()?.canonicalize()?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path == current || path == previous || path == launcher {
            continue;
        }
        let Some((version, nonce)) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(concat!(env!("RDH_COMMAND"), "-")))
            .and_then(|n| n.strip_suffix(std::env::consts::EXE_SUFFIX))
            .and_then(|n| n.rsplit_once('-'))
        else {
            continue;
        };
        if nonce.len() != 16
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || !crate::update::valid_version(version)
            || storage::private_metadata(&path, false).is_err()
        {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            eprintln!("Cannot retire old Agent image: {error}");
        }
    }
    Ok(())
}

async fn switch(
    root: &Path,
    old: &mut Worker,
    image: &Path,
    version: &str,
    id: &str,
    trace: Option<&Path>,
) -> Result<Worker> {
    let digest = image_digest(image)?;
    let mut next = Worker::spawn(root, image, true, trace)?;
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
            &json!({"file":image.file_name(),"version":version,"sha256":digest}),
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
    } else if let Err(error) = prune_images(root, image, &old.image) {
        eprintln!("Cannot clean up old Agent images: {error}");
    }
    Ok(next)
}

pub async fn launch(shutdown: watch::Receiver<bool>) -> Result<()> {
    launch_with_trace(shutdown, None).await
}
pub async fn launch_with_trace(
    mut shutdown: watch::Receiver<bool>,
    path: Option<&Path>,
) -> Result<()> {
    if let Some(dir) = slot()? {
        return crate::trace::capture(path, |trace| worker(&dir, shutdown, trace)).await;
    }
    let config = binding::prepare_options(false)?.config;
    // Direct Gateway bindings have no Core takeover acknowledgement. Preserve
    // their foreground process and existing local update lifecycle.
    if DeviceConfig::read(&config).is_ok_and(|cfg| cfg.discovery_url.is_none()) {
        return crate::trace::capture(path, |trace| async move {
            let (stop, rx) = watch::channel(false);
            let task = crate::app::launch_with_trace(
                binding::prepare_options(true)?,
                rx,
                stop.clone(),
                trace,
            );
            tokio::pin!(task);
            tokio::select! {
                result = &mut task => result,
                _ = shutdown.changed() => { let _ = stop.send(true); task.await }
            }
        })
        .await;
    }
    // The supervisor owns the interactive terminal. A second launch may
    // have a pending startup decision even while the worker holds its lock.
    if !binding::pending_unbind(&config)? {
        crate::startup::confirm_pending(&config)?;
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
    binding::await_worker_exit(&config).await?;
    let base = std::env::current_exe()?.canonicalize()?;
    let original = env!("CARGO_PKG_VERSION").to_owned();
    let mut fallback = false;
    let (image, mut version) = selected(&root).unwrap_or_else(|e| {
        eprintln!("Cannot load installed Agent update ({e}); using bundled Agent");
        fallback = true;
        (base.clone(), original.clone())
    });
    let mut active = match Worker::spawn(&root, &image, false, path) {
        Ok(worker) => worker,
        Err(e) if image != base => {
            eprintln!("Cannot start installed Agent update ({e}); using bundled Agent");
            fallback = true;
            version = original;
            Worker::spawn(&root, &base, false, path)?
        }
        Err(e) => return Err(e),
    };
    if let Ok(Some(previous)) = read(&root.join("status"))
        && (fallback
            || matches!(
                previous["state"].as_str(),
                Some("downloading" | "checking" | "switching")
            ))
    {
        let state = if !fallback && previous["version"] == version {
            "updated"
        } else {
            "interrupted"
        };
        let _ = put(
            &root.join("status"),
            &json!({"state":state,"id":previous["id"],"version":version}),
        );
    }
    let mut last_failure = None;
    loop {
        tokio::select! {
            _=shutdown.changed()=>{active.stop().await?;return Ok(());}
            status=active.child.wait()=>{return if status?.success(){Ok(())}else{Err(Error::message("Agent worker failed"))};}
            _=sleep(TICK)=>{}
        }
        let request = active.dir.join("request");
        // Update I/O must never unwind the supervisor and drop a serving worker.
        let wanted = match read(&request) {
            Ok(Some(value)) => value,
            Ok(None) => {
                last_failure = None;
                continue;
            }
            Err(e) => {
                if last_failure.is_none() {
                    eprintln!("Cannot read update request: {e}");
                    last_failure = Some(String::new());
                }
                continue;
            }
        };
        let Some(id) = wanted.as_str().filter(|s| crate::cluster::identifier(s)) else {
            let _ = binding::remove_private(&request);
            continue;
        };
        if last_failure.as_deref() == Some(id) {
            continue;
        }
        let operation = async {
            binding::remove_private(&request)?;
            put(
                &root.join("status"),
                &json!({"state":"downloading","id":id}),
            )?;
            let Some((target, image)) = crate::self_update::prepare_online(&root, &version).await?
            else {
                return Ok("current");
            };
            put(
                &root.join("status"),
                &json!({"state":"checking","id":id,"version":target}),
            )?;
            match switch(&root, &mut active, &image, &target, id, path).await {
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
        if let Err(e) = put(&root.join("status"), &status) {
            eprintln!("Cannot persist Agent update status: {e}");
            let _ = put(
                &active.dir.join("failed"),
                &json!({"id":id,"state":"failed","version":version}),
            );
        }
        last_failure = Some(id.to_owned());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn local_update_follows_the_launcher_across_handover() {
        let config = std::env::temp_dir().join(format!(
            "rdh-local-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        let root = binding::sidecar(&config, ".updates");
        directory(&root).unwrap();
        let dir = root.join("a".repeat(32));
        directory(&dir).unwrap();
        put(&dir.join("state"), &json!("active")).unwrap();
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":"old"}),
        )
        .unwrap();
        assert!(active_slot(&root).is_err());
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":crate::process_identity::current().unwrap()}),
        )
        .unwrap();
        put(
            &root.join("status"),
            &json!({"id":"old","state":"updated","version":"1.0.0"}),
        )
        .unwrap();
        let launcher = async {
            let file = dir.join("request");
            let id = loop {
                if let Some(id) = read(&file).unwrap() {
                    break id;
                }
                sleep(Duration::from_millis(10)).await;
            };
            assert_ne!(id, "old");
            assert_eq!(slot_status(&dir, Some("concurrent")).unwrap()["id"], id);
            binding::remove_private(&file).unwrap();
            put(
                &root.join("status"),
                &json!({"id":id,"state":"switching","version":"2.0.0"}),
            )
            .unwrap();
            sleep(TICK * 2).await;
            fs::remove_dir_all(&dir).unwrap();
            put(
                &root.join("status"),
                &json!({"id":id,"state":"updated","version":"2.0.0"}),
            )
            .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            let (result, ()) = tokio::join!(request_local(&config), launcher);
            result.unwrap();
        })
        .await
        .unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn image_retention_keeps_current_previous_and_unrelated_files() {
        let root = std::env::temp_dir().join(format!(
            "rdh-retention-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        directory(&root).unwrap();
        let old = root.join("rdh-agent-1.0.0-0000000000000001");
        let previous = root.join("rdh-agent-1.0.1-rc.2-0000000000000002");
        let current = root.join("rdh-agent-1.0.2-0000000000000003");
        let other = root.join("rdh-agent-1.0.0-not-an-image");
        let link = root.join("rdh-agent-1.0.0-0000000000000004");
        for path in [&old, &previous, &current, &other] {
            put(path, &json!("fixture")).unwrap();
        }
        std::os::unix::fs::symlink(&other, &link).unwrap();
        prune_images(&root, &current, &previous).unwrap();
        assert!(!old.exists());
        assert!(previous.exists() && current.exists() && other.exists() && link.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }
}
