//! One private, memory-only snapshot per local endpoint and owner selection.
use super::{Connection, Endpoint, Fault, MAX_CATALOG, Result, TTL, permissions::Snapshot};

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) type Catalog = BTreeMap<String, Value>;
#[derive(Default)]
pub(super) struct Discovery {
    pub tools: Option<Arc<Catalog>>,
    pub loading: Option<Arc<tokio::sync::Notify>>,
    pub failed: bool,
    pub expires: Option<Instant>,
    pub changed: Arc<AtomicBool>,
}

impl Discovery {
    pub fn status(&self) -> &'static str {
        if self.loading.is_some() {
            "initializing"
        } else if self.tools.is_some() {
            if !self.failed
                && self.expires.is_some_and(|t| t > Instant::now())
                && !self.changed.load(Ordering::Acquire)
            {
                "ready"
            } else {
                "stale"
            }
        } else if self.failed {
            "failed"
        } else {
            "pending"
        }
    }
}

// A public hint never broadens RDH visibility. All caches stay owner-local.
// Older protocols without hints use a short TTL. No hint on a modern list
// and an explicit zero both mean the next request must revalidate.
fn hints(page: &Value, modern: bool) -> Result<(Duration, &'static str)> {
    let ttl = match page.get("ttlMs") {
        Some(v) => Duration::from_millis(v.as_u64().ok_or(Fault::PROTOCOL)?).min(TTL),
        None if modern => Duration::ZERO,
        None => TTL,
    };
    let scope = match page.get("cacheScope").map(Value::as_str) {
        None | Some(Some("private")) => "private",
        Some(Some("public")) => "public",
        _ => return Err(Fault::PROTOCOL),
    };
    Ok((ttl, scope))
}

// Copy only protocol fields used for discovery, never _meta or runtime output.
fn public_tool(t: &mut Value) -> Result<Value> {
    let mut obj = serde_json::Map::new();
    if !t["inputSchema"].is_object() {
        return Err(Fault::PROTOCOL);
    }
    for key in [
        "name",
        "description",
        "inputSchema",
        "outputSchema",
        "annotations",
    ] {
        if let Some(v) = t.get_mut(key) {
            let valid = match key {
                "name" | "description" => v.is_string(),
                _ => v.is_object(),
            };
            if !valid {
                return Err(Fault::PROTOCOL);
            }
            if key == "annotations" {
                v.as_object_mut().unwrap().retain(|k, item| {
                    matches!(
                        k.as_str(),
                        "readOnlyHint" | "destructiveHint" | "idempotentHint" | "openWorldHint"
                    ) && item.is_boolean()
                });
            }
            obj.insert(key.to_string(), v.take());
        }
    }
    Ok(Value::Object(obj))
}

pub(super) async fn fetch(
    conn: &mut Connection,
    endpoint: &Endpoint,
    grants: &Snapshot,
) -> Result<(Catalog, Instant)> {
    let mut expires = Instant::now() + TTL;
    let mut scope = None;
    let mut tools = BTreeMap::new();
    let mut params = json!({});
    let mut total = 0;
    for _ in 0..16 {
        let started = Instant::now();
        let mut result = conn.request("tools/list", params).await?;
        let (ttl, visibility) = hints(&result, conn.modern())?;
        expires = expires.min(started + ttl);
        if scope
            .replace(visibility)
            .is_some_and(|old| old != visibility)
        {
            return Err(Fault::PROTOCOL);
        }
        if conn.invalidated() {
            return Err(Fault::CHANGED);
        }
        total += serde_json::to_vec(&result)
            .map_err(|_| Fault::PROTOCOL)?
            .len();
        if total > MAX_CATALOG {
            return Err(Fault::LIMIT);
        }
        for t in result["tools"].as_array_mut().ok_or(Fault::PROTOCOL)? {
            let name = t["name"].as_str().ok_or(Fault::PROTOCOL)?;
            if !endpoint.server.allow_tools.contains(name) || !grants.allows(&endpoint.name, name) {
                continue;
            }
            if tools.contains_key(name) {
                return Err(Fault::PROTOCOL);
            }
            tools.insert(name.to_owned(), public_tool(t)?);
        }
        if result["nextCursor"].is_null() {
            return Ok((tools, expires));
        }
        let cursor = result["nextCursor"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or(Fault::PROTOCOL)?;
        params = json!({"cursor":cursor});
    }
    Err(Fault::LIMIT)
}

impl Endpoint {
    // Capture a single snapshot, release the read lock before copying a page.
    // Shared initializations can return their own result even for ttlMs=0.
    pub(super) fn page(&self, params: &Value, grants: &Snapshot, shared: bool) -> Option<Value> {
        let tools = {
            let view = self.catalog.read().expect("MCP catalog");
            if view.loading.is_some()
                || view.failed
                || view.changed.load(Ordering::Acquire)
                || (!shared && view.status() != "ready")
            {
                return None;
            }
            view.tools.clone()?
        };
        let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
        let offset = params["offset"].as_u64().unwrap_or(0).min(256) as usize;
        let mut visible = tools
            .iter()
            .filter(|(t, _)| self.server.allow_tools.contains(*t) && grants.allows(&self.name, t))
            .skip(offset);
        let items: Vec<_> = visible
            .by_ref()
            .take(limit)
            .map(|(_, t)| t.clone())
            .collect();
        let next = visible.next().map(|_| offset + items.len());
        let mut page = json!({"catalog":"ready","next_offset":next});
        page["tools"] = Value::Array(items);
        Some(page)
    }
}
