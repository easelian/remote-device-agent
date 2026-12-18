//! Local control uses the existing private profile directory and instance watch.
//! Only a fixed verb and service name cross this boundary. Reload always reads
//! the device's own private policy. There is no Hub operation for that action.
use super::{Events, Manager, config::identifier};
use crate::{
    binding::{self, Running, sidecar},
    config::DeviceConfig,
    error::{Error, Result},
    policy::{self, Policy},
    random,
    rpc::Runtime,
    storage,
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, RwLock, RwLockReadGuard, atomic::Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    List,
    Tools(String),
    Check(String),
    Enable(String),
    Disable(String),
    Reload,
}

impl Command {
    pub(crate) fn parse(args: &[&str]) -> Result<Self> {
        match args {
            ["list"] => Ok(Self::List),
            ["reload"] => Ok(Self::Reload),
            [verb, name] if identifier(name, 64) => match *verb {
                "tools" => Ok(Self::Tools((*name).into())),
                "check" => Ok(Self::Check((*name).into())),
                "enable" => Ok(Self::Enable((*name).into())),
                "disable" => Ok(Self::Disable((*name).into())),
                _ => Err(usage()),
            },
            _ => Err(usage()),
        }
    }
}

fn usage() -> Error {
    Error::message(format!(
        "Use {} mcp list | reload | tools SERVER | check SERVER | enable SERVER | disable SERVER",
        crate::COMMAND
    ))
}

pub(crate) struct Live {
    events: Events,
    manager: RwLock<Option<Manager>>,
    pub(crate) enabled: watch::Sender<bool>,
}

fn manager(policy: &Policy, path: Option<&Path>, events: &Events) -> Result<Option<Manager>> {
    policy
        .mcp
        .as_ref()
        .map(|s| Manager::open(s, path, events.clone()))
        .transpose()
}

const BUSY: &str = "Local MCP is busy. Retry after the active operation finishes.";
impl Live {
    pub(crate) fn new(policy: &Policy, path: Option<&Path>, token: &str) -> Result<Self> {
        let events = Events::new(token);
        Ok(Self {
            manager: RwLock::new(manager(policy, path, &events)?),
            events,
            enabled: watch::channel(policy.mcp.is_some()).0,
        })
    }
    pub(crate) async fn drain(&self) {
        self.events.children.closed().await
    }

    pub(crate) fn active(&self) -> bool {
        *self.enabled.borrow()
    }
    // A read lease covers the complete operation, including its permission check.
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, Option<Manager>> {
        self.manager.read().expect("MCP configuration")
    }
    fn reload(&self, config: &DeviceConfig, policy: &Policy, path: &Path) -> Result<Option<bool>> {
        let result = self.apply(config, policy, path);
        // Only a validated change waiting for in-flight operations should
        // block new requests. A later edit can replace or cancel the change.
        if let Some(manager) = self.read().as_ref() {
            manager
                .reloading
                .store(matches!(result, Ok(None)), Ordering::Release);
        }
        result
    }

    fn apply(&self, config: &DeviceConfig, policy: &Policy, path: &Path) -> Result<Option<bool>> {
        let next = Policy::load(path, config).map_err(|_| {
            Error::message(
                "Cannot load the private policy. Check JSON, permissions and MCP settings.",
            )
        })?;
        if next.non_mcp_digest != policy.non_mcp_digest && next.mcp.is_some() {
            return Err(Error::message(
                "Changes outside mcp require an Agent restart.",
            ));
        }
        let Ok(mut current) = self.manager.try_write() else {
            if let (Some(manager), Some(settings)) = (self.read().as_ref(), next.mcp.as_ref())
                && manager.matches(settings)
            {
                return Ok(Some(false));
            }
            return Ok(None);
        };
        let changed = match (current.as_mut(), next.mcp.as_ref()) {
            (Some(m), Some(settings)) => m.reconfigure(settings)?,
            (None, None) => false,
            _ => {
                if let Some(m) = current.as_ref() {
                    m.close();
                }
                *current = manager(&next, Some(path), &self.events)?;
                self.enabled.send_replace(current.is_some());
                true
            }
        };

        Ok(Some(changed))
    }
}

fn execute(manager: Option<&Manager>, policy: &Policy, cmd: &Command) -> Result<String> {
    let permits = |name: &str| policy.allowed.as_ref().is_none_or(|ops| ops.contains(name));
    if !permits("get_mcp_settings") {
        return Err(Error::message("Local policy blocks MCP settings."));
    }
    let Some(m) = manager else {
        return if *cmd == Command::List {
            Ok("Local MCP is off.".into())
        } else {
            Err(Error::message("Enable MCP in the private policy first."))
        };
    };
    let grants = m.permissions.current();
    let name = match cmd {
        Command::List => {
            let mut lines = vec![];
            for (name, endpoint) in &m.endpoints {
                let tools = &endpoint.server.allow_tools;
                let n = tools.iter().filter(|t| grants.allows(name, t)).count();
                let status = if !grants.enabled(name) {
                    "disabled"
                } else if n == 0 {
                    "hidden"
                } else {
                    "enabled"
                };
                let kind = if endpoint.server.command.is_some() {
                    "stdio"
                } else {
                    "http"
                };
                lines.push(format!(
                    "{name}  {kind}  {status}  {n}/{} selected  catalog={}",
                    tools.len(),
                    if grants.exports(name, tools) {
                        endpoint.status()
                    } else {
                        "off"
                    }
                ));
            }
            if !permits("call_mcp_tool") {
                lines.push("Local policy blocks AI tool calls.".into());
            }
            if !permits("list_mcp_servers") || !permits("list_mcp_tools") {
                lines.push("Local policy restricts AI discovery.".into());
            }
            return Ok(lines.join("\n"));
        }
        Command::Tools(s) | Command::Check(s) | Command::Enable(s) | Command::Disable(s) => {
            s.as_str()
        }
        Command::Reload => return Err(usage()),
    };
    let endpoint = m
        .endpoints
        .get(name)
        .ok_or_else(|| Error::message("Unknown local MCP service."))?;
    let tools = &endpoint.server.allow_tools;
    let selected: Vec<_> = tools.iter().filter(|t| grants.allows(name, t)).collect();
    let deadline = Instant::now() + Duration::from_secs(8);
    match cmd {
        Command::Enable(_) | Command::Disable(_) => {
            if !permits("set_mcp_settings") {
                return Err(Error::message("Local policy blocks MCP changes."));
            }
            let enabled = matches!(cmd, Command::Enable(_));
            if grants.enabled(name) != enabled {
                m.change(&json!({"revision":grants.revision,"server":name,"enabled":enabled,"allowed":selected}),deadline)
                    .map_err(|e|Error::message(e.message))?;
            }
            Ok(format!(
                "{name}  {}  {}/{} selected",
                if enabled { "enabled" } else { "disabled" },
                selected.len(),
                tools.len()
            ))
        }
        Command::Tools(_) => Ok(tools
            .iter()
            .map(|tool| {
                let status = if !grants.allows(name, tool) {
                    "blocked"
                } else if !grants.enabled(name) {
                    "disabled"
                } else if !permits("call_mcp_tool") {
                    "policy-blocked"
                } else {
                    "allowed"
                };
                format!("{tool}  {status}")
            })
            .collect::<Vec<_>>()
            .join("\n")),
        Command::Check(_) => {
            if !permits("check_mcp_export") || !permits("list_mcp_tools") {
                return Err(Error::message("Local policy blocks export checks."));
            }
            if !grants.enabled(name) || selected.is_empty() {
                return Err(Error::message("Service disabled or no tools selected."));
            }
            let report = tokio::runtime::Handle::current()
                .block_on(m.run(
                    "check_mcp_export",
                    &json!({"server":name,"revision":grants.revision}),
                    deadline,
                ))
                .map_err(|e| Error::message(e.message))?;
            let available: std::collections::BTreeSet<_> = report["available"]
                .as_array()
                .expect("local MCP report")
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            let lines = selected
                .iter()
                .map(|tool| {
                    format!(
                        "{tool}  {}",
                        if available.contains(tool.as_str()) {
                            "listed"
                        } else {
                            "missing"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            if available.len() == selected.len() {
                Ok(lines)
            } else {
                Err(Error::message(format!(
                    "Export incomplete for {name}\n{lines}"
                )))
            }
        }
        _ => Err(usage()),
    }
}

const REQUEST: &str = ".mcp-command.json";
const RESPONSE: &str = ".mcp-response.json";
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    instance: String,
    id: String,
    expires: u64,
    command: Command,
}
#[derive(Deserialize, Serialize)]
struct Reply {
    id: String,
    output: std::result::Result<String, String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// A single private command slot per profile. The profile lock also prevents
// a second manager from editing grants while a worker is starting or stopping.
pub async fn run(command: Command) -> Result<()> {
    let path = binding::prepare_options(false)?.config;
    let _lock =
        binding::acquire(&[sidecar(&path, ".mcp-cli")]).map_err(|_| Error::message(BUSY))?;
    if binding::pending_unbind(&path)? {
        return Err(Error::message("Unbind is pending."));
    }
    let Some(instance) = binding::active_nonce(&path)? else {
        let _profile = binding::acquire(std::slice::from_ref(&path))?;
        let config = DeviceConfig::read(&path)?;
        crate::private_roots::check(&config.roots, Some(&path))?;
        let policy = Policy::load(&path, &config).map_err(|_| {
            Error::message(
                "Cannot load the private policy. Check JSON, permissions and MCP settings.",
            )
        })?;
        policy.ensure_sandbox_supported()?;
        let events = Events::new(&config.token);
        let offline = manager(&policy, Some(&path), &events)?;
        if command == Command::Reload {
            println!("Policy validated. Agent is stopped.");
        } else {
            let output =
                tokio::task::spawn_blocking(move || execute(offline.as_ref(), &policy, &command))
                    .await
                    .map_err(|_| Error::message("Local MCP command interrupted."))?;
            events.children.closed().await;
            println!("{}", output?);
        }
        return Ok(());
    };
    let id = random::hex_token::<16>()?;
    let req = sidecar(&path, REQUEST);
    let resp = sidecar(&path, RESPONSE);
    binding::remove_private(&resp)?;
    storage::write_private_replace(
        &req,
        &serde_json::to_vec(&Request {
            instance,
            id: id.clone(),
            expires: now() + 4,
            command,
        })?,
    )?;
    let outcome = tokio::time::timeout(Duration::from_secs(11), async {
        loop {
            if let Some(bytes) = binding::read_optional(&resp)? {
                let reply: Reply = serde_json::from_slice(&bytes)?;
                if reply.id == id {
                    binding::remove_private(&resp)?;
                    return reply.output.map_err(Error::message);
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    binding::remove_private(&req)?;
    let output=outcome.map_err(|_|Error::message("Agent did not confirm this request. Check its version and MCP settings before retrying."))??;
    println!("{output}");
    Ok(())
}

fn reload(runtime: &Runtime, path: &Path) -> Result<Option<bool>> {
    let (config, policy) = runtime.mcp_context();
    runtime.mcp.reload(config, policy, path)
}

fn stamp(path: &Path) -> Option<(SystemTime, u64, u64)> {
    let m = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    let id = {
        use std::os::unix::fs::MetadataExt;
        m.ino() ^ m.ctime_nsec() as u64
    };
    #[cfg(not(unix))]
    let id = 0;
    Some((m.modified().ok()?, m.len(), id))
}

// File notifications are hints. Re-read only private, validated files and
// never replay a command if the reply could not be delivered.
pub(crate) async fn serve(runtime: &Arc<Runtime>, running: &Running, path: &Path) {
    let policy = policy::sidecar_path(path);
    let request = sidecar(path, REQUEST);
    let mut seen = None;
    let mut last = String::new();
    loop {
        running.changes.notified().await;
        let current = stamp(&policy);
        if seen != Some(current) {
            // Coalesce editor writes and atomic replacements. Retry busy
            // generations on the next watch wakeup, never on the RPC path.
            tokio::time::sleep(Duration::from_millis(100)).await;
            if current != stamp(&policy) || binding::pending_unbind(path).unwrap_or(true) {
                continue;
            }
            match reload(runtime, path) {
                Ok(None) => {
                    seen = None;
                }
                result => {
                    seen = Some(current);
                    match result {
                        Ok(Some(true)) => eprintln!("Local MCP configuration reloaded."),
                        Err(e) => eprintln!("MCP reload failed. Previous settings retained. {e}"),
                        _ => {}
                    }
                }
            }
        }
        if !request.exists() || binding::pending_unbind(path).unwrap_or(true) {
            continue;
        }
        let Ok(Some(bytes)) = binding::read_optional(&request) else {
            continue;
        };
        if bytes.len() > 1024 {
            continue;
        }
        let Ok(req) = serde_json::from_slice::<Request>(&bytes) else {
            continue;
        };
        if req.instance != running.nonce()
            || req.id == last
            || req.id.len() != 32
            || req.expires < now()
            || req.expires > now() + 5
        {
            continue;
        }
        last = req.id.clone();
        let result = if req.command == Command::Reload {
            reload(runtime, path).and_then(|change| match change {
                None => {
                    seen = None;
                    Err(Error::message(BUSY))
                }
                Some(true) => Ok("Local MCP configuration reloaded.".into()),
                Some(false) => Ok("Local MCP configuration is current.".into()),
            })
        } else {
            let runtime = Arc::clone(runtime);
            let Ok(output) = tokio::task::spawn_blocking(move || {
                if req.expires < now() {
                    return Err(Error::message(BUSY));
                }
                let (_, policy) = runtime.mcp_context();
                execute(runtime.mcp.read().as_ref(), policy, &req.command)
            })
            .await
            else {
                continue;
            };
            output
        };
        let reply = Reply {
            id: req.id,
            output: result.map_err(|e| e.to_string()),
        };
        if let Ok(bytes) = serde_json::to_vec(&reply)
            && storage::write_private_replace(&sidecar(path, RESPONSE), &bytes).is_err()
        {
            eprintln!("Unable to publish local MCP command result.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_local_verbs_only() {
        assert_eq!(Command::parse(&["list"]).unwrap(), Command::List);
        assert_eq!(
            Command::parse(&["check", "issue-1"]).unwrap(),
            Command::Check("issue-1".into())
        );
        for args in [
            &["call", "tool"][..],
            &["check", "../x"],
            &["enable"],
            &["reload", "file"],
            &["list", "--all"],
        ] {
            assert!(Command::parse(args).is_err());
        }
    }
}
