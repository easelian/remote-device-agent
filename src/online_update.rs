//! A stable launcher owns the child processes. Only the device's current worker
//! receives management commands. A candidate cannot publish an installed version.
mod events;
pub(crate) mod offline;
mod owner;
mod tracking;
use crate::self_update::{self, PreparedUpdate};
use crate::{
    binding,
    config::DeviceConfig,
    error::{Error, Result},
    network::Network,
    storage,
};
pub(crate) use events::Changes;
use owner::Owner;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::watch, time::sleep};
pub(crate) use tracking::Progress;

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
    if let Some(dir) = owner::local_slot() {
        return Ok(Some(dir));
    }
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
    // A successful rename can leave /proc/self/exe pointing at a deleted
    // inode for the rest of the supervisor's lifetime.
    static BASE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(base) = BASE.get() {
        return Ok(base.clone());
    }
    let base = std::env::current_exe()?.canonicalize()?;
    Ok(BASE.get_or_init(|| base).clone())
}
pub(crate) fn managed() -> bool {
    owner::local_slot().is_some() || std::env::var_os(SLOT).is_some()
}
pub(crate) fn supports_install() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    managed()
        && *SUPPORTED.get_or_init(|| {
            launcher_executable().is_ok_and(|path| !crate::installation::npm_managed_at(&path))
        })
}

pub(crate) fn update_status(id: Option<&str>, deadline: Instant) -> Result<Value> {
    let dir =
        slot()?.ok_or_else(|| Error::message("Online updates require the managed launcher"))?;
    if id.is_some() && crate::installation::npm_managed_at(&launcher_executable()?) {
        return Err(Error::message("Use npm to upgrade this installation"));
    }
    let _guard = if id.is_some() {
        Some(tracking::lock(dir.parent().unwrap(), deadline)?)
    } else {
        None
    };
    slot_status(&dir, id).map(|v| tracking::public(&v))
}
// Admission callers hold the root lock. Never remove a different, newer request.
fn clear_completed(dir: &Path, status: &Value) -> Result<()> {
    if tracking::pending(status) || !status["id"].is_string() {
        return Ok(());
    }
    let path = dir.join("request");
    if let Some(v) = read(&path)?
        && (v == status["id"] || v["id"] == status["id"])
    {
        binding::remove_private(&path)?;
    }
    Ok(())
}

fn slot_status(dir: &Path, id: Option<&str>) -> Result<Value> {
    queue_status(dir, id, None)
}

fn queue_status(
    dir: &Path,
    id: Option<&str>,
    route: Option<&self_update::RouteHint>,
) -> Result<Value> {
    let root = dir.parent().unwrap();
    let failure = read(&dir.join("failed"))?;
    let status = if let Some(last) = failure {
        last
    } else {
        tracking::current(root)?.unwrap_or_else(|| json!({"state":"idle"}))
    };
    if let Some(id) = id {
        if !crate::cluster::identifier(id) {
            return Err(Error::message("Invalid update ID"));
        }
        if status["offline"] == true
            && matches!(
                status["state"].as_str(),
                Some("downloading" | "checking" | "switching")
            )
        {
            return Err(Error::message(
                "A local offline update is already in progress",
            ));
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
        if read(&dir.join("state"))? != Some(json!("active"))
            || !tracking::live(&read(&dir.join("parent"))?.unwrap_or_default())?
        {
            return Err(Error::message("Agent is not active"));
        }
        let parent = read(&dir.join("parent"))?.unwrap_or_default();
        let identity =
            json!({"pid":parent["pid"],"birth":parent["birth"],"launcher":parent["launcher"]});
        if let Some(previous) = tracking::recent(root, id, &identity) {
            return Ok(previous);
        }
        clear_completed(dir, &status)?;
        let file = dir.join("request");
        binding::remove_private(&dir.join("failed"))?;
        let request = match route {
            None => json!(id),
            Some(route) => json!({"id":id, "route":route}),
        };
        match storage::write_private_new(&file, &serde_json::to_vec(&request)?) {
            Ok(()) => {}
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let pending = read(&file)?.unwrap_or(json!(id));
        if pending.get("outage").is_some() {
            return Err(Error::message("A local offline update is queued"));
        }
        let pending_id = pending
            .as_str()
            .or_else(|| pending["id"].as_str())
            .ok_or_else(|| Error::message("Invalid queued update"))?;
        return Ok(json!({"state":"queued","id":pending_id}));
    }
    Ok(status)
}

// Older launchers already publish a private directory per worker. Do not
// guess from the newest entry: a crashed worker can leave its slot behind.
fn active_slot(root: &Path) -> Result<PathBuf> {
    find_slot(root, "active")
}
fn find_slot(root: &Path, expected: &str) -> Result<PathBuf> {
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
        if read(&dir.join("state"))?.as_ref().and_then(Value::as_str) != Some(expected) {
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

pub(crate) fn diagnose(config: &Path) {
    if let Ok(Some((_, status))) = binding::active(config)
        && let Some(version) = status["version"].as_str()
    {
        println!("Running version: {version}");
    }
    if let Ok(dir) = active_slot(&binding::sidecar(config, ".updates"))
        && let Ok(Some(parent)) = read(&dir.join("parent"))
    {
        if let Some(version) = parent["launcher_version"].as_str() {
            println!("Launcher process version: {version}");
        } else {
            println!("Legacy launcher: stop the Agent and update the native installation.");
        }
    }
}

pub(crate) async fn follow_existing(config: &Path) -> Result<bool> {
    let root = binding::sidecar(config, ".updates");
    if !root.is_dir() {
        return Ok(false);
    }
    storage::private_metadata(&root, true)?;
    let Some(s) = tracking::current(&root)? else {
        return Ok(false);
    };
    if !tracking::pending(&s) || !tracking::live(&s["owner"])? {
        return Ok(false);
    }
    if s["owner"]["launcher"] != json!(launcher_executable()?) {
        return Err(Error::message(
            "Another installation is updating this profile. Check doctor.",
        ));
    }
    println!("Following update already in progress.");
    let parent = s["owner"].clone();
    tracking::follow(&root, s, &parent, None).await?;
    Ok(true)
}

pub(crate) async fn request_local(config: &Path, outage: Option<&str>) -> Result<()> {
    let root = binding::sidecar(config, ".updates");
    let guard = tracking::lock(&root, tracking::deadline())?;
    if let Some(s) = tracking::current(&root)?
        && tracking::pending(&s)
        && tracking::live(&s["owner"])?
        && s["owner"]["launcher"] == json!(launcher_executable()?)
    {
        drop(guard);
        let parent = s["owner"].clone();
        return tracking::follow(&root, s, &parent, None).await;
    }
    let dir = match outage {
        Some(token) => find_slot(&root, &format!("disconnected:{token}"))?,
        None => active_slot(&root)?,
    };
    let parent =
        read(&dir.join("parent"))?.ok_or_else(|| Error::message("Missing launcher identity"))?;
    if parent["install_protocol"] != 1 {
        return Err(Error::message(
            "Legacy launcher: stop the Agent and update the native installation first.",
        ));
    }
    if parent["launcher"].as_str().map(Path::new) != Some(launcher_executable()?.as_path()) {
        return Err(Error::message(
            "The running Agent uses another installation. Check doctor.",
        ));
    }
    let id = crate::random::hex_token::<16>()?;
    // Web requests contain an ID only. Local route hints go into the private
    // one-shot request, never the public task, recent results or worker env.
    let route = if parent["update_route_protocol"] == 1 {
        self_update::RouteHint::local()?
    } else {
        eprintln!("This launcher uses its own update network settings.");
        None
    };
    let initial = if let Some(token) = outage {
        if parent["offline_protocol"] != 1 {
            return Err(Error::message(
                "This launcher requires an active Core connection.",
            ));
        }
        let previous = slot_status(&dir, None)?;
        clear_completed(&dir, &previous)?;
        if matches!(
            previous["state"].as_str(),
            Some("downloading" | "checking" | "switching")
        ) {
            return Err(Error::message("An Agent update is already in progress"));
        }
        println!(
            "Core disconnected. The release source must be reachable. Checking local readiness only."
        );
        binding::remove_private(&dir.join("failed"))?;
        let file = dir.join("request");
        if let Some(pending) = read(&file)? {
            if pending["outage"] != token || !pending["id"].is_string() {
                return Err(Error::message("A different update is queued"));
            }
            json!({"state":"queued","id":pending["id"]})
        } else {
            storage::write_private_new(
                &file,
                &serde_json::to_vec(&json!({"id":id,"outage":token,"route":route}))?,
            )?;
            json!({"state":"queued","id":id})
        }
    } else {
        queue_status(&dir, Some(&id), route.as_ref())?
    };
    let identity =
        json!({"pid":parent["pid"],"birth":parent["birth"],"launcher":parent["launcher"]});
    drop(guard);
    tracking::follow(&root, initial, &identity, Some(&dir)).await
}

struct Worker {
    image: PathBuf,
    owner: Owner,
    dir: PathBuf,
}
impl Worker {
    fn spawn(
        root: &Path,
        image: &Path,
        trial: bool,
        trace: Option<&Path>,
        local: bool,
        offline_id: Option<&str>,
    ) -> Result<Self> {
        let id = crate::random::hex_token::<16>()?;
        let dir = root.join(&id);
        directory(&dir)?;
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":crate::process_identity::current()?,"trial":trial,"launcher":launcher_executable()?,"launcher_version":env!("CARGO_PKG_VERSION"),"install_protocol":1,"update_route_protocol":1,"offline_protocol":u8::from(cfg!(target_os="linux")),"offline_id":offline_id}),
        )?;
        if local {
            return Ok(Self {
                owner: Owner::local(&dir)?,
                dir,
                image: image.to_owned(),
            });
        }
        let mut command = Command::new(image);
        #[cfg(windows)]
        {
            // Keep interactive workers on the launcher's console (including Ctrl+C).
            // A background launcher has no console for a new worker to inherit.
            // SAFETY: GetConsoleWindow has no preconditions.
            if unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null() {
                command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
            }
        }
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
            owner: Owner::Child(Box::new(child)),
            image: image.to_owned(),
        })
    }
    fn command(&self, cmd: &str) -> Result<()> {
        put(&self.dir.join("command"), &json!(cmd))
    }
    async fn state(&mut self, expected: &str, limit: Duration) -> Result<()> {
        let until = Instant::now() + limit;
        // Arm before reading so a transition just after the read also wakes
        // us. Keep the original bounded rescan if notifications are lost.
        let mut changes = Changes::new(&self.dir, TICK);
        loop {
            changes.changed().await;
            if self.owner.finished()? {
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
        }
    }
    async fn stop(&mut self) -> Result<()> {
        if let Owner::Local { stop, .. } = &self.owner {
            let _ = stop.send(true);
            return self.owner.wait().await;
        }
        if let Err(error) = self.command("stop") {
            eprintln!("Cannot notify worker to stop ({error}); terminating it");
            if let Owner::Child(child) = &mut self.owner
                && child.try_wait()?.is_none()
            {
                child.start_kill()?;
            }
        }
        if let Owner::Child(child) = &mut self.owner {
            match tokio::time::timeout(Duration::from_secs(12), child.wait()).await {
                Ok(status) => {
                    status?;
                }
                Err(_) => child.kill().await?,
            }
        }
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if self.owner.finished().unwrap_or(false) {
            let _ = fs::remove_dir_all(&self.dir);
        } else if let Owner::Local { task, .. } = &self.owner {
            // Only exceptional unwinding reaches this path. Do not detach.
            task.abort();
        }
    }
}

async fn probe(offline: bool) -> Result<()> {
    let options = binding::prepare_options(false)?;
    let cfg = DeviceConfig::read(&options.config)?;
    let policy = crate::policy::Policy::load(&options.config, &cfg)?;
    policy.ensure_sandbox_supported()?;
    let discovery = cfg
        .discovery_url
        .as_deref()
        .ok_or_else(|| Error::message("This binding does not use a Core"))?;
    let network = Network::from_env()?;
    if offline {
        return Ok(());
    }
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
    // Check parent PID and birth at least once a second even without local events.
    let local = pid == std::process::id();
    let mut changes = Changes::new(dir, Duration::from_secs(if local { 5 } else { 1 }));
    let mut command_error = false;
    let mut command = || -> Result<String> {
        if !local && !crate::process_identity::running(pid, birth)? {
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
    let mut expected = if parent["trial"] == true {
        Some(self_update::digest(
            &binding::prepare_options(false)?.config,
        )?)
    } else {
        None
    };
    if parent["trial"] == true {
        tokio::time::timeout(
            Duration::from_secs(25),
            probe(parent["offline_id"].is_string()),
        )
        .await
        .map_err(|_| Error::message("Candidate Core probe timed out"))??;
        let prepared = if parent["install_protocol"] == 1 {
            PENDING_COMMIT.store(true, std::sync::atomic::Ordering::Release);
            "prepared-gated"
        } else {
            "prepared"
        };
        put(&dir.join("state"), &json!(prepared))?;
        let mut transition = Changes::new(dir, TICK);
        loop {
            transition.changed().await;
            match command()?.as_str() {
                "start" => break,
                "stop" => return Ok(()),
                _ => {}
            };
            if *shutdown.borrow() {
                return Ok(());
            }
        }
    }
    loop {
        let mut opts = binding::prepare_options(expected.is_none())?;
        if let Some(fingerprint) = expected.as_deref() {
            if !binding_matches(&opts.config, fingerprint) {
                return Ok(());
            }
            opts.server = DeviceConfig::read(&opts.config)?.gateway_url;
        }
        let (stop, rx) = watch::channel(false);
        let config_path = opts.config.clone();
        let attempt_binding = expected.clone();
        let launch = crate::app::launch_with_trace(
            opts,
            rx,
            stop.clone(),
            trace.clone(),
            attempt_binding.as_deref(),
        );
        tokio::pin!(launch);
        let mut suspend = false;
        loop {
            tokio::select! {
                result=&mut launch=>{result?;break;}
                _=shutdown.changed()=>{let _=stop.send(true);(&mut launch).await?;return Ok(());}
                _=changes.changed()=>{
                    match command()?.as_str(){
                        "stop"=>{let _=stop.send(true);(&mut launch).await?;return Ok(());}
                        cmd if cmd.starts_with("freeze:")=>{
                            if let Some(id)=cmd.rsplit(':').next()
                                && matches!(read(&dir.join("state")), Ok(Some(state)) if state == format!("drained:{id}")){
                                suspend=true;
                                let _=stop.send(true);
                            }
                        }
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
        let fingerprint = match self_update::digest(&config_path) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        };
        put(&dir.join("state"), &json!("paused"))?;
        let mut transition = Changes::new(dir, TICK);
        loop {
            transition.changed().await;
            match command()?.as_str() {
                "resume" => {
                    expected = Some(fingerprint);
                    put(&dir.join("state"), &json!("resuming"))?;
                    break;
                }
                "stop" => return Ok(()),
                _ => {}
            };
            if *shutdown.borrow() {
                return Ok(());
            }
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

// One trial per process. Never close admission again on ordinary reconnects.
static PENDING_COMMIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn pending_commit() -> bool {
    PENDING_COMMIT.load(std::sync::atomic::Ordering::Acquire)
}

fn published_after_unlock(target: &Path, image: &Path) -> Result<bool> {
    // A matching file alone is insufficient: rename precedes directory sync,
    // which can still roll back. Do not recover or steal the launcher's lock.
    let _guard = crate::profile_lock::ProfileLocks::acquire(&[target.to_owned()])?;
    Ok(self_update::digest(target)? == image_digest(image)?)
}

// Run on the session reader before it can dispatch any newly queued RPC.
pub(crate) async fn await_publication(
    shutdown: &mut watch::Receiver<bool>,
    offline: bool,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    if !PENDING_COMMIT.load(Ordering::Acquire) {
        return Ok(());
    }
    let dir = slot()?.ok_or_else(|| Error::message("Missing trial slot"))?;
    let target = launcher_executable()?;
    let image = std::env::current_exe()?;
    put(&dir.join("state"), &json!("awaiting-commit"))?;
    let mut check_at = Instant::now() + Duration::from_secs(2);
    let mut changes = Changes::new(&dir, TICK);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Err(Error::message("Update interrupted")),
            _ = changes.changed() => {}
        }
        if *shutdown.borrow() {
            return Err(Error::message("Update interrupted"));
        }
        if let Ok(Some(command)) = read(&dir.join("command")) {
            match command.as_str() {
                Some("commit") => break,
                Some("stop") => return Err(Error::message("Update cancelled")),
                _ => {}
            }
        }
        if Instant::now() >= check_at {
            if published_after_unlock(&target, &image).unwrap_or(false) {
                break;
            }
            check_at = Instant::now() + Duration::from_secs(2);
        }
    }
    PENDING_COMMIT.store(false, Ordering::Release);
    if offline {
        return Ok(());
    }
    // A broken diagnostic file must not tear down an already committed session.
    for _ in 0..3 {
        if report("active").is_ok() {
            return Ok(());
        }
        sleep(TICK).await;
    }
    eprintln!("Agent installed and serving; cannot persist the worker acknowledgement");
    Ok(())
}

fn image_digest(path: &Path) -> Result<String> {
    storage::private_metadata(path, false)?;
    self_update::digest(path)
}

pub(crate) fn selected(root: &Path) -> Result<(PathBuf, String)> {
    let base = launcher_executable()?;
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
    let digest = image_digest(&image)?;
    // Legacy selection records can omit sha256. Verify it whenever present.
    if record.get("sha256").is_some_and(|value| value != &digest) {
        return Err(Error::message("Installed Agent image checksum mismatch"));
    }
    Ok((image, version.into()))
}

// Run after publishing the installation and reaping the old worker.
// Only versioned worker images belong to this cache.
fn prune_images(root: &Path, current: &Path, previous: &Path) -> Result<()> {
    let launcher = launcher_executable()?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path == current || path == previous || path == launcher {
            continue;
        }
        let Some((version, nonce)) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("rdh-"))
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

fn confirm_active(config: &Path, worker: &Worker, version: &str) -> Result<()> {
    let instance = binding::read_instance(config)?
        .map(|raw| serde_json::from_slice::<Value>(&raw))
        .transpose()?
        .ok_or_else(|| Error::message("Missing active worker"))?;
    let status = &instance["status"];
    let pid = worker
        .owner
        .pid()
        .ok_or_else(|| Error::message("Candidate exited"))?;
    if instance["pid"] != pid
        || !crate::process_identity::running(pid, instance["started"].as_str().unwrap_or(""))?
        || status["state"] != "active"
        || status["version"] != version
        || !status["instance_id"].is_string()
        || status["device_id"] != DeviceConfig::read(config)?.device_id
        || !status["connection"]["connection_id"].is_string()
        || status["connection"]["instance_id"] != status["instance_id"]
        || status["connection"]["device_id"] != status["device_id"]
    {
        return Err(Error::message("Candidate has not taken ownership on Core"));
    }
    Ok(())
}

// A command rename can be visible even if the subsequent directory sync
// failed. Only a successful read proving "pause" absent cancels recovery.
fn pause_may_be_visible(result: Result<Option<Value>>, expected: &str) -> bool {
    !result.is_ok_and(|command| command.as_ref().and_then(Value::as_str) != Some(expected))
}

pub(crate) fn binding_matches(path: &Path, fingerprint: &str) -> bool {
    matches!(binding::pending_unbind(path), Ok(false))
        && self_update::digest(path).is_ok_and(|digest| digest == fingerprint)
}

enum AfterUpdate {
    Continue,
    Resumed,
    Stop,
    Failed,
}

struct Handover<'a> {
    root: &'a Path,
    config: &'a Path,
    id: &'a str,
    trace: Option<&'a Path>,
    shutdown: watch::Receiver<bool>,
    outage: Option<&'a str>,
    fingerprint: String,
    progress: &'a Progress<'a>,
}

async fn binding_lost(path: &Path, fingerprint: &str) {
    while binding_matches(path, fingerprint) {
        sleep(TICK).await;
    }
}

impl Handover<'_> {
    fn publish(&self, worker: &Worker, update: &PreparedUpdate) -> Result<()> {
        update.commit(|| {
            if image_digest(&worker.image)? != update.digest {
                return Err(Error::message(
                    "Candidate differs from the verified release",
                ));
            }
            if self.outage.is_some() {
                offline::confirm(self.config, worker, &update.version, self.id)?;
            } else {
                confirm_active(self.config, worker, &update.version)?;
            }
            if *self.shutdown.borrow() || !binding_matches(self.config, &self.fingerprint) {
                return Err(Error::message("Agent is stopping"));
            }
            Ok(())
        })
    }

    async fn switch(
        &self,
        old: &mut Worker,
        image: &Path,
        update: &PreparedUpdate,
        after: &mut AfterUpdate,
    ) -> Result<Worker> {
        let (root, trace, id, version) = (self.root, self.trace, self.id, &update.version);
        if image_digest(image)? != update.digest {
            return Err(Error::message("Worker checksum changed before launch"));
        }
        if !binding_matches(self.config, &self.fingerprint) {
            *after = AfterUpdate::Stop;
            return Err(Error::message("Binding changed before handover"));
        }
        let mut next = Worker::spawn(root, image, true, trace, false, self.outage.map(|_| id))?;
        let mut pausing = false;
        let mut cancel = self.shutdown.clone();
        let attempt = async {
            next.state("prepared-gated", Duration::from_secs(30))
                .await?;
            self.progress.publish(json!({"state":"switching","stage":"handover","version":version,"sha256":update.digest}))?;
            let pause = if let Some(token) = self.outage {
                offline::verify_outage(self.config, old, token)?;
                format!("freeze:{token}:{id}")
            } else {
                "pause".into()
            };
            pausing = true;
            if let Err(error) = old.command(&pause) {
                pausing = pause_may_be_visible(read(&old.dir.join("command")), &pause);
                return Err(error);
            }
            if let Some(token) = self.outage {
                offline::wait_paused(old, token, id).await?;
            } else {
                old.state("paused", Duration::from_secs(20)).await?;
            }
            if !binding_matches(self.config, &self.fingerprint) {
                return Err(Error::message("Binding changed during handover"));
            }
            next.command("start")?;
            next.state("awaiting-commit", Duration::from_secs(60))
                .await?;
            self.publish(&next, update)
        };
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => Err(Error::message("Agent is stopping")),
            _ = binding_lost(self.config,&self.fingerprint) => Err(Error::message("Binding changed during update")),
            result = attempt => result,
        };
        if let Err(error) = result {
            // Reap before resuming. Until recovery is confirmed, an error must
            // leave the foreground service with a failing exit status.
            *after = AfterUpdate::Failed;
            next.stop().await?;
            if *self.shutdown.borrow() || !binding_matches(self.config, &self.fingerprint) {
                *after = AfterUpdate::Stop;
            } else if pausing {
                let recovery = async {
                    for _ in 0..5 {
                        if old.command("resume").is_ok()
                            || read(&old.dir.join("command"))
                                .is_ok_and(|v| v.as_ref().and_then(Value::as_str) == Some("resume"))
                        {
                            if self.outage.is_some() {
                                return offline::resumed(self.config, old).await;
                            }
                            return old.state("active", Duration::from_secs(65)).await;
                        }
                        sleep(TICK).await;
                    }
                    Err(Error::message(
                        "Cannot resume the previous Agent. Restart the service.",
                    ))
                };
                tokio::select! {
                    biased;
                    _=cancel.changed()=>*after=AfterUpdate::Stop,
                    _=binding_lost(self.config,&self.fingerprint)=>*after=AfterUpdate::Stop,
                    res=recovery=>{ res?; *after=AfterUpdate::Resumed; }
                }
            } else {
                *after = AfterUpdate::Continue;
            }
            return Err(error);
        }
        // Publication is irreversible here. Failure to notify is recoverable:
        // the candidate independently observes the published digest.
        if let Err(error) = next.command("commit") {
            eprintln!("Installed Agent; worker will verify the installation: {error}");
        }
        // The committed worker remains active even if reaping the old one takes time.
        if let Err(e) = old.stop().await {
            eprintln!("Retiring old Agent: {e}");
        } else if let Err(error) = prune_images(root, image, &old.image) {
            eprintln!("Cannot clean up old Agent images: {error}");
        }
        Ok(next)
    }
}

fn recover_status(
    root: &Path,
    previous: &Value,
    confirmed: bool,
    version: &str,
    installed: bool,
) -> Result<()> {
    let mut result = json!({"id":previous["id"],"owner":previous["owner"],"version":version,"stage":"recovery","state":if confirmed{"updated"}else{"interrupted"}});
    if installed && !confirmed {
        result["outcome"] = json!("installed-unconfirmed");
        result["version"] = previous["version"].clone();
    }
    tracking::finish(root, &result)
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
                None,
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
            if binding::report_existing(&config).await? {
                return Ok(());
            }
            return Err(e);
        }
    };
    binding::await_worker_exit(&config).await?;
    let base = launcher_executable()?;
    let original = env!("CARGO_PKG_VERSION").to_owned();
    let mut installed = original.clone();
    let mut installed_digest = self_update::digest(&base)?;
    let mut fallback = false;
    let (image, mut version) = selected(&root).unwrap_or_else(|e| {
        eprintln!("Cannot load installed Agent update ({e}); using bundled Agent");
        fallback = true;
        (base.clone(), original.clone())
    });
    let local = cfg!(target_os = "linux")
        && !fallback
        && image == base
        && path.is_none()
        && base.file_name() == Some(std::ffi::OsStr::new(crate::COMMAND))
        && !crate::installation::npm_managed_at(&base)
        && DeviceConfig::read(&config).is_ok_and(|cfg| cfg.discovery_url.is_some());
    let mut active = match Worker::spawn(&root, &image, false, path, local, None) {
        Ok(worker) => worker,
        Err(e) if image != base => {
            eprintln!("Cannot start installed Agent update ({e}); using bundled Agent");
            fallback = true;
            version = original;
            Worker::spawn(&root, &base, false, path, false, None)?
        }
        Err(e) => return Err(e),
    };
    let identity = tracking::owner()?;
    let recovery_start = Instant::now();
    let mut deferred: Option<Value> = None;
    let mut recovery = tracking::current(&root).ok().flatten().filter(|record| {
        fallback
            || matches!(
                record["state"].as_str(),
                Some("downloading" | "checking" | "switching")
            )
    });
    let mut changes = Changes::new(&active.dir, Duration::from_secs(5));
    let mut last_failure = None;
    loop {
        tokio::select! {
            _=shutdown.changed()=>{active.stop().await?;return Ok(());}
            status=active.owner.wait()=>return status,
            _=changes.changed()=>{}
        }
        if let Some(ref result) = deferred {
            if let Ok(_guard) = tracking::lock(&root, tracking::deadline())
                && tracking::finish(&root, result).is_ok()
            {
                deferred = None;
            }
            changes.retry();
            continue;
        }
        if let Some(previous) = recovery.as_ref() {
            changes.retry();
            let installed_target = !fallback
                && previous["offline"] != true
                && previous["state"] == "switching"
                && previous["version"] == installed
                && installed == version
                && previous["sha256"] == installed_digest
                && active.image == base;
            let confirmed = installed_target && confirm_active(&config, &active, &version).is_ok();
            if installed_target && !confirmed && recovery_start.elapsed() < Duration::from_secs(65)
            {
                continue;
            }
            let Ok(_guard) = tracking::lock(&root, tracking::deadline()) else {
                continue;
            };
            if recover_status(
                &root,
                previous,
                confirmed,
                &version,
                installed_target
                    || (previous["state"] == "switching"
                        && previous["version"] == installed
                        && previous["sha256"] == installed_digest),
            )
            .is_ok()
            {
                recovery = None;
            }
            continue;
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
        let outage = wanted["outage"].as_str();
        let request_id = wanted.as_str().or_else(|| wanted["id"].as_str());
        let Some(id) = request_id.filter(|s| crate::cluster::identifier(s)) else {
            let _ = binding::remove_private(&request);
            continue;
        };
        let stop = shutdown.clone();
        let mut after = AfterUpdate::Continue;
        let progress = Progress {
            root: &root,
            id,
            offline: outage.is_some(),
            owner: &identity,
            summary: Default::default(),
            switches: Default::default(),
        };
        let consumed = {
            let Ok(_guard) = tracking::lock(&root, tracking::deadline()) else {
                changes.retry();
                continue;
            };
            if read(&request).ok().flatten().as_ref() != Some(&wanted) {
                continue;
            }
            if last_failure.as_deref() == Some(id)
                || tracking::recent(&root, id, &identity).is_some()
            {
                // A temporary sharing violation can outlast terminal publication.
                // Revisit on directory change or the periodic backstop.
                if binding::remove_private(&request).is_ok() {
                    last_failure = None;
                }
                continue;
            }
            if let Err(error) = progress.publish(json!({"state":"downloading","stage":"lookup"})) {
                eprintln!("Cannot record update request: {error}");
                changes.retry();
                continue;
            }
            binding::remove_private(&request)
        };
        let operation = async {
            consumed?;
            let hint = serde_json::from_value(wanted["route"].clone())?;
            let fingerprint = self_update::digest(&config)?;
            if let Some(token) = outage {
                offline::verify_outage(&config, &active, token)?;
            }
            let mut cancel = stop.clone();
            let ready = tokio::select! {
                biased;
                _ = cancel.changed() => return Err(Error::message("Agent is stopping")),
                _ = async {while !active.owner.finished().unwrap_or(true) { sleep(TICK).await; }} => return Err(Error::message("Agent exited during download")),
                result = self_update::prepare(&config, &base, &installed_digest, &installed,Some(&progress),hint) => result?,
            };
            let Some(update) = ready else {
                if version != installed {
                    return Err(Error::message(
                        "Running version is ahead of the available installation. Retry when the release is available.",
                    ));
                }
                if let Some(token) = outage {
                    offline::verify_outage(&config, &active, token)?;
                } else {
                    confirm_active(&config, &active, &version)?;
                }
                return Ok("current");
            };
            let handover = Handover {
                root: &root,
                config: &config,
                id,
                trace: path,
                shutdown: stop.clone(),
                outage,
                fingerprint,
                progress: &progress,
            };
            match crate::update::compare_versions(&update.version, &version)? {
                std::cmp::Ordering::Less => {
                    return Err(Error::message("Refusing to downgrade the running Agent"));
                }
                std::cmp::Ordering::Equal => {
                    if outage.is_some() {
                        return Err(Error::message(
                            "Stop the Agent to repair a legacy installation while disconnected",
                        ));
                    }
                    // Older launchers saved only a selected worker. Repair the
                    // native installation without bouncing this live session.
                    progress.publish(json!({"state":"switching","stage":"installation","version":version,"sha256":update.digest}))?;
                    handover.publish(&active, &update)?;
                }
                std::cmp::Ordering::Greater => {
                    progress.publish(json!({"state":"checking","stage":"worker startup","version":update.version}))?;
                    let image = update.worker_image(&root)?;
                    match handover
                        .switch(&mut active, &image, &update, &mut after)
                        .await
                    {
                        Ok(next) => active = next,
                        Err(e) => {
                            let _ = fs::remove_file(image);
                            return Err(e);
                        }
                    }
                }
            }
            let switched = update.version != version;
            installed_digest = update.digest.clone();
            installed = update.version.clone();
            version = installed.clone();
            drop(update); // Release installation lock before notification fallback.
            if outage.is_some() {
                return Ok(if offline::acknowledged(&mut active, id).await {
                    "installed-local"
                } else {
                    "interrupted"
                });
            }
            if switched
                && active
                    .state("active", Duration::from_secs(8))
                    .await
                    .is_err()
            {
                eprintln!(
                    "Installed Agent {version}; worker acknowledgement unavailable. Check doctor."
                );
                return Ok("interrupted");
            }
            if confirm_active(&config, &active, &version).is_err() {
                return Ok("interrupted");
            }
            Ok("updated")
        };
        let outcome = operation.await;
        let guard = tracking::lock(&root, tracking::deadline());
        if outcome.is_err()
            && guard.is_ok()
            && read(&request).ok().flatten().as_ref() == Some(&wanted)
        {
            let _ = binding::remove_private(&request);
        }
        changes = Changes::new(&active.dir, Duration::from_secs(5));
        let mut status =
            json!({"id":id,"version":version,"owner":identity,"offline":outage.is_some()});
        progress.annotate(&mut status);
        match outcome {
            Ok(state) => {
                status["state"] = json!(state);
                if state == "interrupted" {
                    status["outcome"] = json!("installed-unconfirmed");
                }
            }
            Err(error) => {
                eprintln!("Online Agent update failed: {error}");
                status["state"] = json!("failed");
                status["stage"] = read(&root.join("status"))
                    .ok()
                    .flatten()
                    .filter(|v| v["id"] == id)
                    .map(|v| v["stage"].clone())
                    .unwrap_or_default();
                status["reason"] = json!(tracking::reason(&error));
                if let Error::Io(e) = &error {
                    status["os_error"] = json!(e.raw_os_error());
                }
                status["outcome"] = json!(match after {
                    AfterUpdate::Resumed => "rolled-back",
                    AfterUpdate::Failed => "recovery-failed",
                    AfterUpdate::Continue if confirm_active(&config, &active, &version).is_ok() =>
                        "still-running",
                    _ => "unconfirmed",
                });
            }
        }
        if let Err(e) = guard.and_then(|_guard| tracking::finish(&root, &status)) {
            eprintln!("Cannot persist Agent update status: {e}");
            deferred = Some(status);
            changes.retry();
        }
        match after {
            AfterUpdate::Continue | AfterUpdate::Resumed => last_failure = Some(id.to_owned()),
            AfterUpdate::Stop => return active.stop().await,
            AfterUpdate::Failed => {
                active.stop().await?;
                return Err(Error::message(
                    "Agent recovery failed. Restart the service.",
                ));
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn stale_request_after_delete_failure_does_not_block_next_admission() {
        let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
        let dir = root.join("b".repeat(32));
        directory(&root).unwrap();
        directory(&dir).unwrap();
        let _guard = tracking::lock(&root, tracking::deadline()).unwrap();
        let parent = tracking::owner().unwrap();
        put(&dir.join("parent"), &parent).unwrap();
        put(&dir.join("state"), &json!("active")).unwrap();
        let old = json!({"id":"old","state":"failed","owner":parent});
        tracking::finish(&root, &old).unwrap();
        let file = dir.join("request");
        put(&file, &json!("old")).unwrap();
        assert_eq!(slot_status(&dir, Some("next")).unwrap()["id"], "next");
        clear_completed(&dir, &old).unwrap();
        assert_eq!(read(&file).unwrap(), Some(json!("next")));
        drop(_guard);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_update_route_stays_private_when_a_web_update_joins() {
        let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
        let dir = root.join("c".repeat(32));
        directory(&root).unwrap();
        directory(&dir).unwrap();
        let guard = tracking::lock(&root, tracking::deadline()).unwrap();
        put(&dir.join("parent"), &tracking::owner().unwrap()).unwrap();
        put(&dir.join("state"), &json!("active")).unwrap();
        let route =
            json!({"mode":true,"proxy":"http://proxy.invalid:3128","no_proxy":"private.invalid"});
        let hint = serde_json::from_value(route.clone()).unwrap();
        let queued = queue_status(&dir, Some("local"), Some(&hint)).unwrap();
        assert_eq!(queued, json!({"state":"queued","id":"local"}));
        let web = slot_status(&dir, Some("web")).unwrap();
        assert_eq!(web, queued);
        let file = dir.join("request");
        assert_eq!(
            read(&file).unwrap(),
            Some(json!({"id":"local","route":route}))
        );
        clear_completed(&dir, &json!({"id":"local","state":"updated"})).unwrap();
        assert!(!file.exists());
        drop(guard);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pause_write_failure_requires_resume_unless_proven_unpublished() {
        for pause in ["pause", "freeze:token:transaction"] {
            assert!(pause_may_be_visible(Ok(Some(json!(pause))), pause));
            assert!(pause_may_be_visible(
                Err(Error::message("read failed")),
                pause
            ));
            assert!(!pause_may_be_visible(Ok(None), pause));
            assert!(!pause_may_be_visible(Ok(Some(json!("resume"))), pause));
        }
    }

    #[test]
    fn visible_rename_does_not_admit_work_before_durable_commit() {
        let root = std::env::temp_dir().join(format!(
            "rdh-publication-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        directory(&root).unwrap();
        let target = root.join(crate::COMMAND);
        let image = root.join("worker");
        storage::write_private_new(&image, b"next").unwrap();
        fs::write(&target, b"next").unwrap();
        let lock = binding::acquire(std::slice::from_ref(&target)).unwrap();
        assert!(published_after_unlock(&target, &image).is_err());
        // A slow directory sync fails and rename rolls back.
        fs::write(&target, b"old").unwrap();
        drop(lock);
        assert!(!published_after_unlock(&target, &image).unwrap());
        fs::write(&target, b"next").unwrap();
        assert!(published_after_unlock(&target, &image).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_stop_notification_reaps_the_candidate_before_resume() {
        let dir = std::env::temp_dir().join(format!(
            "rdh-stop-{}",
            crate::random::hex_token::<12>().unwrap()
        ));
        directory(&dir).unwrap();
        directory(&dir.join("command")).unwrap();
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut worker = Worker {
            owner: Owner::Child(Box::new(child)),
            dir: dir.clone(),
            image: PathBuf::new(),
        };
        worker.stop().await.unwrap();
        assert!(worker.owner.finished().unwrap());
        drop(worker);
        assert!(!dir.exists());
    }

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
            &json!({"pid":std::process::id(),
            "birth":crate::process_identity::current().unwrap()}),
        )
        .unwrap();
        assert!(
            request_local(&config, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("Legacy launcher")
        );
        assert!(!dir.join("request").exists());
        put(
            &dir.join("parent"),
            &json!({"pid":std::process::id(),"birth":crate::process_identity::current().unwrap(),"launcher":launcher_executable().unwrap(),"install_protocol":1}),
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
            let (result, ()) = tokio::join!(request_local(&config, None), launcher);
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
        let old = root.join("rdh-1.0.0-0000000000000001");
        let previous = root.join("rdh-1.0.1-rc.2-0000000000000002");
        let current = root.join("rdh-1.0.2-0000000000000003");
        let other = root.join("rdh-1.0.0-not-an-image");
        let link = root.join("rdh-1.0.0-0000000000000004");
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
