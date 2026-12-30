use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

use crate::audit::AuditLog;
use crate::binding::{self, Options};
use crate::config::{DeviceConfig, same_hub};
use crate::error::{Error, Result};
use crate::network::Network;
use crate::policy::Policy;
use crate::rpc::Runtime;
use crate::startup::{STARTUP_OPERATIONS, Startup};
use crate::{pairing, session};

fn audit_directory() -> Result<PathBuf> {
    Ok(crate::config::state_base()?.join("remote-device-hub/audit"))
}

pub async fn launch(
    options: Options,
    shutdown: watch::Receiver<bool>,
    stop: watch::Sender<bool>,
) -> Result<()> {
    launch_with_trace(options, shutdown, stop, None, None).await
}

pub(crate) async fn launch_with_trace(
    options: Options,
    shutdown: watch::Receiver<bool>,
    stop: watch::Sender<bool>,
    trace: Option<crate::trace::Trace>,
    expected_binding: Option<&str>,
) -> Result<()> {
    let path = &options.config;
    let targets = std::slice::from_ref(path);
    if binding::pending_unbind(path)? {
        if expected_binding.is_some() {
            return Ok(());
        }
        binding::finish_pending(path, targets).await?;
        println!(concat!(
            "Pending unbind completed. Run ",
            env!("RDH_COMMAND"),
            " again to bind this device."
        ));
        return Ok(());
    }
    crate::startup::confirm_pending(path)?;
    if binding::report_existing(path).await? {
        return Ok(());
    }
    let mut locks = binding::acquire(targets)?;
    // Recheck under the instance lock: unbind can race with startup.
    if binding::pending_unbind(path)? {
        return Ok(());
    }
    if let Some(fingerprint) = expected_binding
        && !crate::online_update::binding_matches(path, fingerprint)
    {
        return Ok(());
    }
    let running = Arc::new(binding::Running::start(path, stop)?);
    let network = Network::from_env()?;
    let mut new_pairing = false;
    let mut just_paired = false;
    let config = match DeviceConfig::read(path) {
        Ok(config) => {
            if !same_hub(&config.gateway_url, &options.server) {
                return Err(Error::message(
                    "The saved binding belongs to a different Hub",
                ));
            }
            crate::private_roots::check(&config.roots, Some(path))?;
            binding::save_roots(&config.roots)?;
            println!("Using saved binding: {}", config.device_id);
            config
        }
        Err(Error::Io(error))
            if expected_binding.is_none() && error.kind() == std::io::ErrorKind::NotFound =>
        {
            if options.roots.is_empty() {
                return Err(Error::message("Choose a local directory before binding"));
            }
            crate::private_roots::check(&options.roots, Some(path))?;
            binding::save_roots(&options.roots)?;
            println!("Target device: {}", crate::system::info().hostname);
            println!(
                "File roots: {}",
                options
                    .roots
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!(
                "File tools stay within the listed directories. Approved shell commands use your OS account permissions."
            );
            // A saved request could have been issued before the login-startup notice.
            new_pairing = !binding::sidecar(path, ".pairing.json").try_exists()?;
            let config = match pairing::pair(
                &network,
                &options.server,
                &options.roots,
                path,
                &running,
                shutdown.clone(),
            )
            .await
            {
                Ok(config) => config,
                Err(_) if *shutdown.borrow() => return Ok(()),
                Err(error) => return Err(error),
            };
            config.write_new(path)?;
            binding::remove_private(&binding::sidecar(path, ".pairing.json"))?;
            just_paired = true;
            println!("Device bound: {}", config.device_id);
            config
        }
        Err(error) => return Err(error),
    };
    if *shutdown.borrow() || binding::pending_unbind(path)? {
        return Ok(());
    }
    let policy = Policy::load(path, &config)?;
    policy.ensure_sandbox_supported()?;
    let audit = if policy.audit.enabled {
        match audit_directory().and_then(|directory| {
            AuditLog::open(
                &directory,
                &config.device_id,
                policy.audit.max_bytes,
                policy.audit.max_files,
                policy.audit.required,
            )
            .map_err(Error::message)
        }) {
            Ok(audit) => Some(Arc::new(audit)),
            Err(error) if policy.audit.required => {
                return Err(Error::message(format!(
                    "The required audit log is unavailable: {error}"
                )));
            }
            Err(_) => {
                eprintln!("Local audit is unavailable; audit health will report it as disabled.");
                None
            }
        }
    } else {
        None
    };
    let startup = if STARTUP_OPERATIONS.is_empty() {
        None
    } else {
        let startup = Startup::new(path)?;
        if new_pairing {
            startup.record_owner_permission()?;
        }
        Some(Arc::new(startup))
    };
    let runtime = Runtime::with_config_path(config.clone(), policy, audit, startup, Some(path))?;
    let browser = runtime.info()["capabilities"]["browser"].clone();
    let browser_status = match browser["reason"].as_str() {
        Some("disabled_by_local_policy") => "disabled in local policy",
        Some("browser_not_installed") => "no configured Chromium executable was found",
        Some("platform_not_supported") => "not supported on this platform",
        Some("platform_or_build_unsupported") => "not supported on this platform by this build",
        Some("browser_policy_unsupported") => {
            "not offered while browser.sites.private_networks is \"deny\""
        }
        Some("shell_enabled") => {
            "not offered while shell access is enabled (browser.shell_coexistence is \"deny\")"
        }
        Some("shell_not_sandboxed") => {
            "not offered while shell commands run outside a sandbox (browser.shell_coexistence is \"sandboxed_only\")"
        }
        Some(_) => "private browser storage is unavailable",
        None => "enabled; launch is checked when a session is opened",
    };
    println!("AI browser sessions: {browser_status}.");
    if browser["available"] == true {
        println!("{}", browser_sites(&browser["sites"]));
        if let Some(line) = browser_shell(&browser["shell"]) {
            println!("{line}");
        }
    }
    if cfg!(any(
        target_os = "linux",
        target_os = "macos",
        all(
            windows,
            feature = "experimental-windows-private-storage",
            feature = "experimental-windows-processes"
        )
    )) {
        println!(
            "Local browser policy: {} (restart after changes).",
            crate::policy::sidecar_path(path).display()
        );
    }
    running.status(json!({"state":"bound","device_id":config.device_id}))?;
    crate::online_update::offline::before_connect(&running, &config, &runtime, shutdown.clone())
        .await?;
    println!("Connecting to the Hub. Keep this terminal open; press Ctrl+C to stop.");
    let session = session::run_with_status(
        &network,
        &config,
        &runtime,
        shutdown,
        Some(running.clone()),
        trace,
        just_paired,
    );
    let outcome = tokio::select! {
        result = session => result,
        () = crate::mcp::local::serve(&runtime, &running, path) => unreachable!(),
    };
    if !runtime.shutdown().await {
        locks.retain_on_drop();
        return Err(Error::message(
            "Agent shutdown did not finish; operation outcomes may be unknown. Inspect the previous Agent and its tasks before restarting.",
        ));
    }
    let revoked = matches!(outcome, Err(Error::AuthorizationRejected(_)))
        && network.binding_missing(&config).await.unwrap_or(false);
    if revoked && !binding::pending_unbind(path)? {
        let command = binding::sidecar(path, ".unbind-command");
        let _command = binding::acquire(std::slice::from_ref(&command))?;
        binding::request_unbind(path)?;
        crate::startup::disable_for_unbind(path)?;
        crate::browser::remove_binding(path, &config.token)?;
        binding::remove_private(path)?;
        binding::remove_private(&binding::sidecar(path, ".pairing.json"))?;
        binding::remove_private(&binding::sidecar(path, ".unbind.json"))?;
        println!(concat!(
            "The Hub revoked this binding. Automatic startup is disabled. Run ",
            env!("RDH_COMMAND"),
            " to bind again."
        ));
    } else if !binding::pending_unbind(path)? {
        outcome?;
    }
    drop(running);
    locks.release()?;
    Ok(())
}

/// One line on where browser sessions may go, shown when the Agent starts.
fn browser_sites(sites: &serde_json::Value) -> String {
    let public = if sites["public"] == "deny" {
        "only the public sites in browser.sites.allow"
    } else {
        "public sites"
    };
    let private = if sites["private_networks"] == "deny" {
        "private networks and this device only where browser.sites.private_allow lists them"
    } else {
        "private networks and this device"
    };
    format!(
        "Browser sites: {public}; {private}. Cloud metadata and link-local addresses are refused unless browser.sites.private_allow lists them."
    )
}

/// What it means that the AI has both a shell and browser sessions on this
/// device, when it has both.
fn browser_shell(shell: &serde_json::Value) -> Option<String> {
    if shell["enabled"] != true {
        return None;
    }
    Some(if shell["sandboxed"] == true {
        "Shell access and browser sessions are both enabled. Shell commands run in the sandbox, which hides the browser's stored logins and this policy from them.".into()
    } else {
        "Shell access and browser sessions are both enabled. A web page can mislead the AI into running a command, and a command can read the browser's stored logins and change this policy. To prevent that, set browser.shell_coexistence to \"sandboxed_only\" or \"deny\".".into()
    })
}

#[cfg(test)]
mod tests {
    use super::{browser_shell, browser_sites};
    use serde_json::json;

    #[test]
    fn the_start_message_says_what_a_shell_beside_the_browser_means() {
        assert_eq!(
            browser_shell(&json!({"enabled":false,"sandboxed":false})),
            None
        );
        let plain = browser_shell(&json!({"enabled":true,"sandboxed":false})).unwrap();
        assert!(plain.contains("can mislead the AI"), "{plain}");
        assert!(plain.contains("sandboxed_only"), "{plain}");
        let sandboxed = browser_shell(&json!({"enabled":true,"sandboxed":true})).unwrap();
        assert!(
            sandboxed.contains("hides the browser's stored logins"),
            "{sandboxed}"
        );
        assert!(!sandboxed.contains("mislead"), "{sandboxed}");
    }

    #[test]
    fn the_start_message_says_where_browser_sessions_may_go() {
        let open = browser_sites(&json!({"public":"allow","private_networks":"allow"}));
        assert!(
            open.starts_with("Browser sites: public sites; private networks and this device."),
            "{open}"
        );
        assert!(
            open.contains("metadata and link-local addresses are refused"),
            "{open}"
        );
        let closed = browser_sites(&json!({"public":"deny","private_networks":"deny"}));
        assert!(closed.contains("browser.sites.allow"), "{closed}");
        assert!(
            closed.contains("only where browser.sites.private_allow lists them"),
            "{closed}"
        );
    }
}
