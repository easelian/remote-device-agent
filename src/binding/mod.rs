//! One selected local binding. Lifecycle intent survives a failed Hub request.
mod local;
mod unbind;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_SERVER, DeviceConfig, ProfilePaths, config_base, local_roots};
use crate::error::{Error, Result};
use crate::{profile_lock::ProfileLocks, storage};

#[cfg(target_os = "linux")]
pub(crate) use local::watch_directory;
pub(crate) use local::{Running, active, active_nonce};
pub use unbind::unbind;

/// Runtime inputs are resolved locally, not accepted as CLI parameters.
pub struct Options {
    pub server: String,
    pub config: PathBuf,
    pub roots: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    roots: BTreeMap<String, String>,
}

pub(crate) fn sidecar(config: &Path, suffix: &str) -> PathBuf {
    let mut path = config.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    optional(storage::read_private(path))
}

pub(crate) fn read_instance(config: &Path) -> Result<Option<Vec<u8>>> {
    optional(storage::read_instance(&sidecar(config, ".instance.json")))
}

fn optional(result: Result<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn remove_private(path: &Path) -> Result<()> {
    if read_optional(path)?.is_some() {
        std::fs::remove_file(path)?;
        #[cfg(unix)]
        storage::sync_directory(&std::fs::File::open(
            path.parent()
                .ok_or_else(|| Error::message("Invalid state path"))?,
        )?)?;
    }
    Ok(())
}

pub(crate) fn pending_unbind(config: &Path) -> Result<bool> {
    let Some(raw) = read_optional(&sidecar(config, ".unbind.json"))? else {
        return Ok(false);
    };
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    if value != serde_json::json!({"version":1,"action":"unbind"}) {
        return Err(Error::message(
            "Invalid pending unbind record; inspect local state",
        ));
    }
    Ok(true)
}

pub(crate) fn request_unbind(config: &Path) -> Result<()> {
    storage::write_private_replace(
        &sidecar(config, ".unbind.json"),
        br#"{"version":1,"action":"unbind"}"#,
    )
}

/// Resolve the saved Hub before selecting the default configuration. Existing
/// default configurations keep their path; callers never have to choose it.
pub fn prepare_options(for_launch: bool) -> Result<Options> {
    let base = config_base()?;
    let settings_path = base.join("remote-device-hub/settings.json");
    let path = ProfilePaths::resolve(&base, DEFAULT_SERVER, "default", None)?.destination;
    let mut options = Options {
        server: DEFAULT_SERVER.into(),
        config: path.clone(),
        roots: BTreeMap::new(),
    };
    if !for_launch || pending_unbind(&path)? {
        return Ok(options);
    }
    if let Some(raw) = read_optional(&path)? {
        let config = DeviceConfig::parse(serde_json::from_slice(&raw)?)?;
        options.server = config.gateway_url;
        options.roots = config.roots;
        // Never substitute different roots for an existing authorization.
        return Ok(options);
    }
    let saved = read_optional(&settings_path)?
        .map(|raw| serde_json::from_slice::<Settings>(&raw))
        .transpose()?
        .map(|settings| settings.roots);
    if let Some((server, roots)) = crate::pairing::pending_options(&path)? {
        options.server = crate::config::validate_gateway(&server)?;
        if roots.is_empty()
            || saved.as_ref().is_some_and(|prior| prior != &roots)
            || checked_roots(&roots, &path)? != roots
        {
            return Err(Error::message(format!(
                "Pending pairing directories changed. Run {} unbind before pairing again.",
                crate::COMMAND
            )));
        }
        options.roots = roots;
    } else if let Some(roots) = saved.filter(|roots| !roots.is_empty()) {
        options.roots = checked_roots(&roots, &path).map_err(|error| {
            Error::message(format!(
                "Cannot reuse the saved directory ({error}). Run {} --work-dir PATH to select an existing project directory.",
                crate::COMMAND
            ))
        })?;
    } else {
        let home = crate::config::home_directory()?;
        let home = home
            .to_str()
            .ok_or_else(|| Error::message("Home directory is not valid Unicode"))?;
        options.roots = checked_roots(
            &BTreeMap::from([("rdh_personal".into(), home.into())]),
            &path,
        )?;
    }
    Ok(options)
}

fn checked_roots(
    roots: &BTreeMap<String, String>,
    config: &Path,
) -> Result<BTreeMap<String, String>> {
    let items = roots
        .iter()
        .map(|(name, path)| format!("{name}={path}"))
        .collect::<Vec<_>>();
    let resolved = local_roots(&items)?;
    crate::private_roots::check(&resolved, Some(config))?;
    Ok(resolved)
}

fn work_root(directory: &Path, config: &Path) -> Result<BTreeMap<String, String>> {
    let path = directory
        .to_str()
        .ok_or_else(|| Error::message("File root is not valid Unicode"))?;
    checked_roots(&BTreeMap::from([("work".into(), path.to_owned())]), config)
}

/// An explicit choice only applies before pairing. The launcher and worker
/// locks also cover the interval before a new pairing request is persisted.
pub fn select_work_dir(directory: &Path) -> Result<()> {
    let config = prepare_options(false)?.config;
    let mut locks = acquire(&[sidecar(&config, ".launcher"), config.clone()])?;
    if read_optional(&config)?.is_some()
        || read_optional(&sidecar(&config, ".pairing.json"))?.is_some()
        || pending_unbind(&config)?
    {
        return Err(Error::message(format!(
            "Cannot change a bound or pending directory. Run {} unbind first.",
            crate::COMMAND
        )));
    }
    save_roots(&work_root(directory, &config)?)?;
    locks.release()
}

pub(crate) fn save_roots(roots: &BTreeMap<String, String>) -> Result<()> {
    let path = config_base()?.join("remote-device-hub/settings.json");
    storage::ensure_parent(&path)?;
    storage::write_private_replace(
        &path,
        &serde_json::to_vec_pretty(&Settings {
            roots: roots.clone(),
        })?,
    )
}

pub(crate) fn acquire(paths: &[PathBuf]) -> Result<ProfileLocks> {
    match ProfileLocks::acquire(paths) {
        Ok(locks) => Ok(locks),
        Err(_) => {
            // Recovery proves the original Agent process has exited. It does
            // not replay its operations or claim that external effects stopped.
            ProfileLocks::recover(paths)?;
            ProfileLocks::acquire(paths)
        }
    }
}

// A crashed launcher releases its lock before the worker observes parent death.
// Only the new launcher waits. A real second launcher still reports the owner.
pub(crate) async fn await_worker_exit(config: &Path) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while let Some((pid, started)) = local::instance_process(config)? {
        if !crate::process_identity::running(pid, &started)? {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::message(
                "Previous Agent worker still running; retry startup",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(())
}

pub(crate) async fn report_existing(config: &Path) -> Result<bool> {
    local::report_existing(config).await
}

pub(crate) async fn finish_pending(config: &Path, paths: &[PathBuf]) -> Result<()> {
    unbind::complete(config, paths).await
}

pub async fn update() -> Result<()> {
    let options = prepare_options(false)?;
    let active = local::active(&options.config)?;
    if crate::installation::npm_managed()? {
        return Err(Error::message(
            "This Agent is managed by npm. Run npm install -g @easelian/remote-device-agent to upgrade.",
        ));
    }
    if pending_unbind(&options.config)? {
        return Err(Error::message(concat!(
            "Finish the pending unbind with ",
            env!("RDH_COMMAND"),
            " unbind before updating"
        )));
    }
    if crate::online_update::follow_existing(&options.config).await? {
        return Ok(());
    }
    if let Some((_, status)) = active {
        if cfg!(target_os = "linux")
            && status["state"] == "disconnected"
            && let Some(token) = status["outage"].as_str()
        {
            return crate::online_update::request_local(&options.config, Some(token)).await;
        }
        if status["state"] != "active" {
            return Err(Error::message(
                "Agent is not connected yet. Retry once it is active.",
            ));
        }
        if !status["connection"].is_object() {
            return Err(Error::message(
                "This connection has no online update launcher. Stop the Agent before updating the installation.",
            ));
        }
        return crate::online_update::request_local(&options.config, None).await;
    }
    // During handover neither worker may own .instance.json. Take locks
    // in launcher -> profile -> installation order, including when stopped.
    let _supervisor = acquire(&[sidecar(&options.config, ".launcher")])?;
    if local::active(&options.config)?.is_some() {
        return Err(Error::message(
            "Agent started during update. Retry once connected.",
        ));
    }
    let _locks = acquire(std::slice::from_ref(&options.config))?;
    crate::self_update::run().await
}
