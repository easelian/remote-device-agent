//! Private, owner-only management RPCs. These are never public MCP tools.
use super::*;
use crate::config::AccessState;
use std::{
    path::{Path, PathBuf},
    sync::{RwLock, RwLockReadGuard},
};

pub(super) struct Access {
    pub(super) path: Option<PathBuf>,
    current: RwLock<DeviceConfig>,
    initial_revision: String,
}

impl Access {
    pub(super) fn new(config: &DeviceConfig, path: Option<&Path>) -> Result<Self> {
        Ok(Self {
            path: path.map(Path::to_owned),
            current: RwLock::new(config.clone()),
            initial_revision: crate::random::hex_token::<16>()?,
        })
    }
    pub(super) fn snapshot(&self) -> DeviceConfig {
        self.current.read().unwrap().clone()
    }
    fn revision<'a>(&'a self, cfg: &'a DeviceConfig) -> &'a str {
        cfg.access_state
            .as_ref()
            .map_or(&self.initial_revision, |v| v.revision.as_str())
    }
    fn ceiling(cfg: &DeviceConfig) -> (bool, bool) {
        if cfg.roots.contains_key("rdh_personal") {
            return (false, false);
        }
        cfg.access_state
            .as_ref()
            .map_or((cfg.allow_write, cfg.allow_shell), |s| {
                (s.member_write, s.member_shell)
            })
    }
    pub(super) fn summary(cfg: &DeviceConfig, write: bool, shell: bool, online: bool) -> Value {
        let (mw, ms) = Self::ceiling(cfg);
        json!({"version":1,"personal":cfg.roots.contains_key("rdh_personal"),
            "member_write":write && mw,"member_shell":shell && ms,"online":online})
    }
    pub(super) fn authorize(
        &self,
        r: &Request,
    ) -> std::result::Result<RwLockReadGuard<'_, DeviceConfig>, Failure> {
        let cfg = self.current.read().unwrap();
        let (mw, ms) = Self::ceiling(&cfg);
        let op = r.operation.as_str();
        let denied = (!r.owner && cfg.roots.contains_key("rdh_personal"))
            || (crate::policy::WRITE_OPERATIONS.contains(&op)
                && !(cfg.allow_write && (r.owner || mw)))
            || (PROCESS_OPERATIONS.contains(&op) && !(cfg.allow_shell && (r.owner || ms)));
        if denied {
            return Err(Failure::new(
                "policy_operation_denied",
                "Operation is outside the device grant",
                "not_sent",
            ));
        }
        Ok(cfg)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    revision: String,
    allow_shell: bool,
    allow_write: bool,
}

impl Runtime {
    fn access_report(&self, cfg: &DeviceConfig) -> Value {
        json!({"revision":self.access.revision(cfg),"allow_shell":cfg.allow_shell,"allow_write":cfg.allow_write})
    }
    pub(super) fn device_access(&self, r: &Request) -> std::result::Result<Value, Failure> {
        let conflict = || {
            Failure::new(
                "operation_conflict",
                "Refresh device permissions",
                "not_sent",
            )
        };
        let unavailable = || {
            Failure::new(
                "operation_unavailable",
                "Permission management unavailable",
                "not_sent",
            )
        };
        let path = self.access.path.as_ref().ok_or_else(unavailable)?;
        if r.operation == "get_device_access" && r.params == json!({}) {
            return Ok(self.access_report(&self.access.snapshot()));
        }
        if r.operation != "set_device_access" {
            return Err(unavailable());
        }
        let change: Change = serde_json::from_value(r.params.clone()).map_err(|_| conflict())?;
        let mut cfg = self
            .access
            .current
            .try_write()
            .map_err(|_| Failure::new("operation_busy", "Device is busy", "not_sent"))?;
        if change.revision != self.access.revision(&cfg) {
            return Err(conflict());
        }
        if change.allow_write == cfg.allow_write && change.allow_shell == cfg.allow_shell {
            return Ok(self.access_report(&cfg));
        }
        let blocked = || {
            Failure::new(
                "policy_operation_denied",
                "Local policy prevents this change",
                "not_sent",
            )
        };
        if change.allow_write != cfg.allow_write && self.sandbox.is_isolated() {
            return Err(blocked());
        }
        if change.allow_write
            && !cfg.allow_write
            && (cfg
                .roots
                .keys()
                .all(|k| self.policy.readonly_roots.contains(k))
                || !crate::policy::WRITE_OPERATIONS.iter().any(|op| {
                    FILE_OPERATIONS.contains(op)
                        && self.policy.allowed.as_ref().is_none_or(|v| v.contains(*op))
                }))
        {
            return Err(blocked());
        }
        if change.allow_shell
            && !cfg.allow_shell
            && (PROCESS_OPERATIONS.is_empty()
                || self
                    .policy
                    .allowed
                    .as_ref()
                    .is_some_and(|v| !v.contains("start_process"))
                || (self.policy.browser.enabled
                    && self
                        .policy
                        .browser
                        .shell_coexistence
                        .refuses(crate::browser::Shell {
                            enabled: true,
                            sandboxed: self.sandbox.is_isolated(),
                        })
                        .is_some()))
        {
            return Err(blocked());
        }
        let disk = DeviceConfig::read(path).map_err(|_| conflict())?;
        if serde_json::to_value(&disk).ok() != serde_json::to_value(&*cfg).ok() {
            return Err(conflict());
        }
        let (member_write, member_shell) = Access::ceiling(&cfg);
        let mut next = cfg.clone();
        next.access_state = Some(AccessState {
            revision: crate::random::hex_token::<16>().map_err(|_| unavailable())?,
            member_write,
            member_shell,
        });
        next.allow_shell = change.allow_shell;
        next.allow_write = change.allow_write;
        if Instant::now() >= r.deadline || self.closing.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        crate::storage::write_private_replace(
            path,
            &serde_json::to_vec_pretty(&next).map_err(|_| unavailable())?,
        )
        .map_err(|_| Failure::new("agent_error", "Check device configuration", "unknown"))?;
        self.files.set_write(next.allow_write);
        self.processes.set_shell(next.allow_shell);
        *cfg = next;
        self.access_changed.send_modify(|v| *v = !*v);
        Ok(self.access_report(&cfg))
    }
}
