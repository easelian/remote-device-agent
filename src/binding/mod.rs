//! One selected local binding. Lifecycle intent survives a failed Hub request.
mod local;
mod unbind;

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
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
pub fn prepare_options(choose_directory: bool) -> Result<Options> {
    let base = config_base()?;
    let settings_path = base.join("remote-device-hub/settings.json");
    let path = ProfilePaths::resolve(&base, DEFAULT_SERVER, "default", None)?.destination;
    let mut options = Options {
        server: DEFAULT_SERVER.into(),
        config: path.clone(),
        roots: BTreeMap::new(),
    };
    if !choose_directory {
        return Ok(options);
    }
    if let Some(raw) = read_optional(&path)? {
        let config = DeviceConfig::parse(serde_json::from_slice(&raw)?)?;
        options.server = config.gateway_url;
        options.roots = config.roots;
        // Never substitute different roots for an existing authorization.
        return Ok(options);
    }
    let pending = read_optional(&sidecar(&path, ".pairing.json"))?;
    let saved = read_optional(&settings_path)?
        .map(|raw| serde_json::from_slice::<Settings>(&raw))
        .transpose()?;
    if let Some(saved) = saved.filter(|s| !s.roots.is_empty()) {
        let roots = local_roots(
            &saved
                .roots
                .iter()
                .map(|(name, path)| format!("{name}={path}"))
                .collect::<Vec<_>>(),
        )?;
        match crate::private_roots::check(&roots, Some(&path)) {
            Ok(()) => options.roots = roots,
            Err(error) if pending.is_some() => {
                return Err(Error::message(format!(
                    "{error} Run {command} unbind to cancel the pending binding before choosing different roots.",
                    command = crate::COMMAND
                )));
            }
            Err(error) => eprintln!("The previously selected directory cannot be reused: {error}"),
        }
    }
    if options.roots.is_empty() {
        options.roots = prompt_roots(&path)?;
    }
    if let Some(raw) = pending {
        let pending: serde_json::Value = serde_json::from_slice(&raw)?;
        options.server = crate::config::validate_gateway(
            pending["server"]
                .as_str()
                .ok_or_else(|| Error::message("Invalid pending Hub"))?,
        )?;
    }
    Ok(options)
}

fn prompt_roots(config: &Path) -> Result<BTreeMap<String, String>> {
    if !std::io::stdin().is_terminal() {
        return Err(Error::message(concat!(
            "Run ",
            env!("RDH_COMMAND"),
            " once in an interactive terminal to choose the directory to share"
        )));
    }
    println!(
        "Choose the directory this device may expose. File tools stay within this directory; shell access, if approved, uses your OS account permissions."
    );
    let default = local_roots(&[])?;
    let offer_default = crate::private_roots::check(&default, Some(config)).is_ok();
    if offer_default {
        print!("Directory [{}]: ", default["work"]);
    } else {
        print!("Enter an existing project directory outside Agent private state (no default): ");
    }
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        return Err(Error::message("Directory selection cancelled"));
    }
    if line.trim().is_empty() {
        return if offer_default {
            Ok(default)
        } else {
            Err(Error::message(concat!(
                "No directory selected. Run ",
                env!("RDH_COMMAND"),
                " again and enter an existing project directory separate from Agent private state."
            )))
        };
    }
    local_roots(&[format!("work={}", line.trim())])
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

pub(crate) fn report_existing(config: &Path) -> Result<bool> {
    local::report_existing(config)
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
