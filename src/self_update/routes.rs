//! Per-update routing. No discovery, connections or timers at Agent startup.
use super::*;
use crate::network::env_prefer_lower;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RouteHint {
    mode: Option<bool>,
    proxy: Option<String>,
    no_proxy: String,
}

// A local CLI can supply a credential-free route to a managed launcher.
// Authentication and CA configuration always remain in the launch environment.
impl RouteHint {
    fn environment() -> Result<Self> {
        let mode = match std::env::var_os("RDH_USE_ENV_PROXY").as_deref() {
            Some(v) if v == "0" => Some(false),
            Some(v) if v == "1" => Some(true),
            None => None,
            _ => return Err(Error::message("RDH_USE_ENV_PROXY must be 0 or 1")),
        };
        let proxy = if mode != Some(true) {
            None
        } else {
            env_prefer_lower("https_proxy", "HTTPS_PROXY")?
        };
        let no_proxy = if proxy.is_some() {
            env_prefer_lower("no_proxy", "NO_PROXY")?.unwrap_or_default()
        } else {
            String::new()
        };
        Ok(Self {
            mode,
            proxy,
            no_proxy,
        })
    }

    // No URLs containing credentials or private query strings in the queue,
    // including when the CLI dies before the launcher consumes the request.
    fn for_queue(mut self) -> Result<Option<Self>> {
        if self.mode != Some(true) {
            self.proxy = None;
            self.no_proxy.clear();
        }
        if let Some(raw) = self.proxy.as_ref() {
            let url = Url::parse(raw).map_err(|_| Error::message("Invalid HTTPS proxy"))?;
            if raw.len() > 2048
                || !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(Error::message("Invalid HTTPS proxy"));
            }
            if !url.username().is_empty() || url.password().is_some() {
                eprintln!("An authenticated proxy must be configured in the launcher environment.");
                self.proxy = None;
                self.no_proxy.clear();
                self.mode = Some(true);
            } else {
                self.proxy = Some(url.origin().ascii_serialization());
            }
        }
        if self.no_proxy.len() > 8192
            || self.no_proxy.contains(['@', '?', '#'])
            || self.no_proxy.contains("://")
        {
            return Err(Error::message("Invalid update NO_PROXY list"));
        }
        Ok((self.mode.is_some() || self.proxy.is_some()).then_some(self))
    }

    pub(crate) fn local() -> Result<Option<Self>> {
        Self::environment()?.for_queue()
    }

    fn resolve(mut self, hint: Option<Self>) -> Result<Self> {
        if let Some(cli) = hint {
            if self.mode.is_some() && cli.mode.is_some() && self.mode != cli.mode {
                return Err(Error::message(
                    "Update proxy setting conflicts with launcher policy",
                ));
            }
            // Never bypass an explicitly configured service proxy or direct-only mode.
            if self.mode.is_none() {
                self.mode = self.mode.or(cli.mode);
                if cli.proxy.is_some() {
                    self.proxy = cli.proxy;
                    self.no_proxy = cli.no_proxy;
                }
            }
        }
        if self.mode != Some(true) {
            self.proxy = None;
        }
        if self.mode == Some(true) && self.proxy.is_none() {
            return Err(Error::message(
                "HTTPS proxy required in the update launcher environment",
            ));
        }
        Ok(self)
    }
}

pub(super) fn network(hint: Option<RouteHint>) -> Result<Network> {
    let hint = hint.map(RouteHint::for_queue).transpose()?.flatten();
    let route = RouteHint::environment()?.resolve(hint)?;
    Network::for_update(route.proxy, &route.no_proxy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn settings(mode: Option<bool>, proxy: Option<&str>) -> RouteHint {
        RouteHint {
            mode,
            proxy: proxy.map(str::to_owned),
            no_proxy: "localhost".into(),
        }
    }

    #[test]
    fn service_policy_and_proxy_secrets_stay_local() {
        let proxy = "http://127.0.0.1:9876";
        let hint = || settings(Some(true), Some(proxy)).for_queue().unwrap();
        let chosen = settings(None, None).resolve(hint()).unwrap();
        assert_eq!(chosen.proxy.as_deref(), Some(proxy));
        assert_eq!(chosen.no_proxy, "localhost");
        assert!(settings(Some(false), None).resolve(hint()).is_err());
        assert!(settings(Some(true), None).resolve(hint()).is_err());
        assert!(settings(None, Some(proxy)).for_queue().unwrap().is_none());
        assert!(
            settings(None, Some(proxy))
                .resolve(None)
                .unwrap()
                .proxy
                .is_none()
        );
        let pinned = settings(Some(true), Some("http://service.invalid"))
            .resolve(hint())
            .unwrap();
        assert_eq!(pinned.proxy.as_deref(), Some("http://service.invalid"));
        assert!(
            settings(Some(true), Some(proxy))
                .resolve(Some(settings(Some(false), None)))
                .is_err()
        );
        let local = settings(Some(true), Some("http://user:private@proxy.invalid:1234"))
            .for_queue()
            .unwrap();
        assert!(!serde_json::to_string(&local).unwrap().contains("private"));
        assert!(settings(None, None).resolve(local).is_err());
        assert!(
            settings(Some(true), Some("http://proxy.invalid/?private"))
                .for_queue()
                .is_err()
        );
    }

    #[test]
    fn speed_is_measured_per_window_and_never_discards_a_near_complete_file() {
        let mut speed = SpeedWindow::default();
        let total = 16 * 1024 * 1024;
        assert!(!speed.slow(Duration::from_secs(9), 1, total));
        assert!(!speed.slow(Duration::from_secs(10), 1024 * 1024, total));
        assert!(speed.slow(Duration::from_secs(20), 1024 * 1024 + 10, total));
        assert!(!speed.slow(Duration::from_secs(30), total - 100, total));
        assert!(!speed.slow(Duration::from_secs(40), total - 10, total));
    }

    async fn request(listener: &TcpListener) -> tokio::net::TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        socket
    }

    #[tokio::test]
    async fn stalled_header_and_partial_body_release_the_download() {
        for partial in [false, true] {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}/", origin.local_addr().unwrap())).unwrap();
            let network = Network::new(None, None, "", None).unwrap();
            let server = async {
                let mut socket = request(&origin).await;
                if partial {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\nold")
                        .await
                        .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(6)).await;
                tokio::time::resume();
                tokio::time::sleep(Duration::from_millis(200)).await;
                drop(socket);
            };
            let (_, result) = tokio::join!(
                server,
                network.get_update(&url, 1024, Duration::from_secs(30))
            );
            assert!(matches!(result, Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::TimedOut));
        }
    }
}
