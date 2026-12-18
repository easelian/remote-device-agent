//! Only the local, private policy selects executables and destinations.
use crate::error::{Error, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    enabled: bool,
    #[serde(default, rename = "mcpServers")]
    pub(super) servers: BTreeMap<String, Server>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Server {
    #[serde(default)]
    pub description: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub url: Option<String>,
    pub allow_tools: BTreeSet<String>,
}

pub(super) fn identifier(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn local_http(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        }
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
}

impl Settings {
    pub(crate) fn parse(raw: Option<&Value>, sandboxed: bool) -> Result<Option<Self>> {
        let Some(raw) = raw else { return Ok(None) };
        let invalid = || {
            Error::message(
                "Invalid private MCP policy: check enabled, mcpServers, transport and allow_tools",
            )
        };
        let settings: Self = serde_json::from_value(raw.clone()).map_err(|_| invalid())?;
        if !settings.enabled {
            return Ok(None);
        }
        if !(1..=16).contains(&settings.servers.len()) {
            return Err(invalid());
        }
        for (name, server) in &settings.servers {
            let transport = match (&server.command, &server.url) {
                (Some(command), None) => {
                    let path = Path::new(command);
                    !sandboxed
                        && path.is_absolute()
                        && !command.contains('\0')
                        && (!cfg!(windows)
                            || path
                                .extension()
                                .is_some_and(|s| s.eq_ignore_ascii_case("exe")))
                        && server.args.len() <= 64
                        && server.args.iter().all(|arg| !arg.contains('\0'))
                }
                (None, Some(url)) => server.args.is_empty() && local_http(url),
                _ => false,
            };
            if !transport
                || !identifier(name, 64)
                || server.description.len() > 512
                || !(1..=256).contains(&server.allow_tools.len())
                || !server.allow_tools.iter().all(|name| identifier(name, 128))
            {
                return Err(invalid());
            }
        }
        Ok(Some(settings))
    }
}
