//! Owner settings can narrow the private policy. No process or network I/O on reads.
use super::{Fault, Manager, Result, Server, config::identifier};
use crate::{config::sha256_hex, error::Error, random, storage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

// Neither credentials nor the private command and its arguments go on disk.
pub(super) fn source(binding: &str, name: &str, server: &Server) -> String {
    sha256_hex(
        &serde_json::to_vec(&(binding, name, &server.command, &server.args, &server.url)).unwrap(),
    )
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
    // Keep the saved grant intact when editing an unrelated service.
    #[serde(skip)]
    unverified: bool,
    enabled: bool,
    allowed: BTreeSet<String>,
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub(super) revision: String,
    grants: BTreeMap<String, Grant>,
}

impl Snapshot {
    pub(super) fn enabled(&self, server: &str) -> bool {
        self.grants
            .get(server)
            .is_none_or(|g| !g.unverified && g.enabled)
    }

    pub(super) fn exports(&self, server: &str, local: &BTreeSet<String>) -> bool {
        self.grants
            .get(server)
            .is_none_or(|g| !g.unverified && g.enabled && !g.allowed.is_disjoint(local))
    }

    // Always intersect with the current local allowlist in the caller.
    pub(super) fn allows(&self, server: &str, tool: &str) -> bool {
        self.grants
            .get(server)
            .is_none_or(|g| !g.unverified && g.allowed.contains(tool))
    }
}

pub(super) struct Permissions {
    path: Option<PathBuf>,
    writer: Mutex<()>,
    snapshot: RwLock<Arc<Snapshot>>,
}

impl Permissions {
    pub(super) fn load(config: Option<&Path>) -> crate::error::Result<Self> {
        let path = config.map(|p| {
            let mut name = p.as_os_str().to_owned();
            name.push(".mcp-access.json");
            PathBuf::from(name)
        });
        let grants: BTreeMap<String, Grant> = match path.as_deref().map(storage::read_private) {
            None => BTreeMap::new(),
            Some(Err(Error::Io(e))) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Some(Ok(bytes)) => serde_json::from_slice(&bytes)?,
            Some(Err(e)) => return Err(e),
        };
        if grants.iter().any(|(name, g)| {
            !identifier(name, 64)
                || g.allowed.len() > 256
                || !g.allowed.iter().all(|t| identifier(t, 128))
        }) {
            return Err(Error::message("Invalid private MCP access settings"));
        }
        Ok(Self {
            path,
            writer: Mutex::new(()),
            snapshot: RwLock::new(Arc::new(Snapshot {
                revision: random::hex_token::<16>()?,
                grants,
            })),
        })
    }

    // Legacy selections have no proof of origin. Re-select explicitly after
    // a binding, command, arguments or URL change.
    pub(super) fn bind(&mut self, name: &str, source: &str) {
        let snapshot = self.snapshot.get_mut().expect("MCP permissions");
        if let Some(grant) = Arc::make_mut(snapshot).grants.get_mut(name) {
            grant.unverified = grant.source != source;
        }
    }

    pub(super) fn invalidate_revision(&mut self) -> crate::error::Result<()> {
        let snapshot = self.snapshot.get_mut().expect("MCP permissions");
        Arc::make_mut(snapshot).revision = random::hex_token::<16>()?;
        Ok(())
    }

    pub(super) fn current(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot.read().expect("MCP permissions"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    revision: String,
    server: String,
    enabled: bool,
    allowed: Vec<String>,
}

impl Manager {
    pub(crate) fn settings(&self, writable: bool) -> Value {
        let snapshot = self.permissions.current();
        let services: Vec<_> = self.endpoints.iter().map(|(name, e)| {
            let tools = &e.server.allow_tools;
            // Read the same snapshot as the selection. Only the owner's settings
            // response needs this distinction, including a saved full allowlist.
            let grant = snapshot.grants.get(name);
            let mode = match grant {
                None => "allowlist",
                Some(g) if g.unverified => "review_required",
                Some(_) => "selection",
            };
            let allowed: Vec<_> = tools.iter().filter(|t| snapshot.allows(name,t)).collect();
            json!({"name":name, "transport":if e.server.command.is_some() {"stdio"} else {"http"},
                   "enabled":snapshot.enabled(name), "tools":tools, "allowed":allowed, "grant_mode":mode})
        }).collect();
        json!({"revision":snapshot.revision, "writable":writable && self.permissions.path.is_some(), "services":services})
    }

    // Runs on the RPC blocking pool. Exclude an in-flight call to this service
    // while publishing. Unrelated services never wait on a filesystem write.
    pub(crate) fn change(&self, params: &Value, deadline: Instant) -> Result<Value> {
        self.change_with(params, deadline, storage::write_private_replace)
    }
    pub(super) fn change_with(
        &self,
        params: &Value,
        deadline: Instant,
        write: impl FnOnce(&Path, &[u8]) -> crate::error::Result<()>,
    ) -> Result<Value> {
        if self.reloading.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Fault::BUSY);
        }
        let change: Change = serde_json::from_value(params.clone()).map_err(|_| Fault::INVALID)?;
        let path = self.permissions.path.as_ref().ok_or(Fault::DENIED)?;
        let endpoint = self.endpoints.get(&change.server).ok_or(Fault::DENIED)?;
        let local = &endpoint.server.allow_tools;
        if change.allowed.len() > local.len() || !change.allowed.iter().all(|t| local.contains(t)) {
            return Err(Fault::DENIED);
        }
        let allowed: BTreeSet<_> = change.allowed.iter().cloned().collect();
        if allowed.len() != change.allowed.len() {
            return Err(Fault::INVALID);
        }
        let _writer = self
            .permissions
            .writer
            .try_lock()
            .map_err(|_| Fault::BUSY)?;
        let before = self.permissions.current();
        if change.revision != before.revision {
            return Err(Fault::new("operation_conflict", "Refresh MCP permissions"));
        }
        // The private file has a hard size limit. Never evict a saved denial
        // to make room for a newly configured service.
        let mut next = (*before).clone();
        let mut state = endpoint.state.try_lock().ok();
        // Only discovery can be interrupted. Once a tool has been admitted,
        // the owner receives busy until its result is known.
        let interrupted = if state.is_none() {
            let view = endpoint.catalog.write().expect("MCP catalog");
            if view.loading.is_none() {
                return Err(Fault::BUSY);
            }
            Some(view)
        } else {
            None
        };
        let mut changed = before.enabled(&change.server) != change.enabled
            || local
                .iter()
                .any(|t| before.allows(&change.server, t) != allowed.contains(t));
        let mut narrower = before.enabled(&change.server)
            && change.enabled
            && !allowed.is_empty()
            && allowed.iter().all(|t| before.allows(&change.server, t));
        next.grants.insert(
            change.server,
            Grant {
                source: endpoint.source.clone(),
                unverified: false,
                enabled: change.enabled,
                allowed,
            },
        );
        next.revision = random::hex_token::<16>().map_err(|_| Fault::IO)?;
        let bytes = serde_json::to_vec(&next.grants).map_err(|_| Fault::IO)?;
        if *self.stop.borrow() || Instant::now() >= deadline {
            return Err(Fault::TIMEOUT);
        }
        // A directory sync can fail after the atomic replacement. Reconcile
        // under the writer lease before admitting another request.
        let uncertain = write(path, &bytes).is_err();
        if uncertain {
            let current = crate::binding::read_optional(path);
            let known_previous = match &current {
                Ok(None) => before.grants.is_empty(),
                Ok(Some(raw)) => {
                    serde_json::from_slice::<BTreeMap<String, Grant>>(raw)
                        .ok()
                        .and_then(|g| serde_json::to_vec(&g).ok())
                        == serde_json::to_vec(&before.grants).ok()
                }
                Err(_) => false,
            };
            if known_previous {
                return Err(Fault::IO);
            }
            if !matches!(current,Ok(Some(ref raw)) if raw==&bytes) {
                // The file can no longer be verified. Deny access until the
                // owner saves a verifiable selection.
                next.grants.get_mut(&endpoint.name).unwrap().enabled = false;
                changed = true;
                narrower = false;
            }
        }
        let next = Arc::new(next);
        *self.permissions.snapshot.write().expect("MCP permissions") = next.clone();
        if changed {
            if let Some(state) = state.as_mut() {
                state.disconnect();
                state.next_check = None;
            }
            let mut view =
                interrupted.unwrap_or_else(|| endpoint.catalog.write().expect("MCP catalog"));
            if let Some(signal) = view.loading.take() {
                signal.notify_one();
                view.failed = true;
            }
            if narrower {
                if let Some(tools) = view.tools.as_mut() {
                    Arc::make_mut(tools).retain(|name, _| next.allows(&endpoint.name, name));
                }
            } else {
                *view = super::catalog::Discovery::default();
            }
        }
        if uncertain {
            return Err(Fault {
                code: "operation_unavailable",
                message: "Could not confirm MCP permissions on disk. Check the selection and save again",
                state: "unknown",
            });
        }
        Ok(self.settings(true))
    }
}
