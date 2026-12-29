//! One local connection policy for pairing HTTP and the Agent WebSocket.
mod routes;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{Uri, header};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::error::{Error, Result};

pub trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}
pub type WebSocket = WebSocketStream<MaybeTlsStream<Box<dyn Socket>>>;

fn enable_websocket_nodelay(stream: &TcpStream) {
    // A second small result can otherwise wait for the peer's delayed ACK.
    if let Err(error) = stream.set_nodelay(true) {
        eprintln!("Could not enable TCP_NODELAY on the Agent WebSocket: {error}");
    }
}

#[derive(Debug)]
pub enum WebSocketError {
    Unauthorized(u16),
    Network(String),
}

pub enum AssignmentError {
    Unauthorized(u16),
    Unavailable(&'static str),
    StaleReconnect,
}

// Proxy URLs may contain credentials: neither this type nor Network implements Debug.
struct ProxyPolicy {
    http: Option<String>,
    https: Option<String>,
    matcher: Matcher,
}

impl ProxyPolicy {
    fn new(http: Option<String>, https: Option<String>, no: &str) -> Result<Self> {
        for value in [&http, &https].into_iter().flatten() {
            let url = Url::parse(value).map_err(|_| Error::message("Invalid local proxy URL"))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(Error::message("Invalid local proxy URL"));
            }
        }
        let matcher = Matcher::builder()
            .http(http.as_deref().unwrap_or(""))
            .https(https.as_deref().unwrap_or(""))
            .no(no)
            .build();
        Ok(Self {
            http,
            https,
            matcher,
        })
    }

    fn raw_for(&self, target: &Url) -> Option<&String> {
        match target.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }
    }

    fn uri(target: &Url) -> Result<Uri> {
        target
            .as_str()
            .parse()
            .map_err(|_| Error::message("Invalid network destination"))
    }

    fn intercept(&self, target: &Url) -> Result<Option<Intercept>> {
        Ok(self.matcher.intercept(&Self::uri(target)?))
    }

    fn proxy_for_http(&self, target: &Url) -> Option<String> {
        let configured = self.raw_for(target)?;
        match self.intercept(target) {
            Ok(Some(_)) => Some(configured.clone()),
            Ok(None) => None,
            // A malformed matcher input must not silently bypass an opted-in proxy.
            Err(_) => Some(configured.clone()),
        }
    }
}

struct WarmTarget {
    node: String,
    boot: String,
    url: Url,
    ip: Option<std::net::IpAddr>,
}

impl WarmTarget {
    fn matches(&self, origin: &str, assigned: &crate::cluster::Assignment) -> bool {
        self.node == assigned.node_id
            && self.boot == assigned.boot_id
            && self.ip == assigned.connect_ip
            && assigned
                .target(origin)
                .is_ok_and(|target| self.url.origin().ascii_serialization() == target)
    }
}

pub(crate) type WarmSocket = tokio_rustls::client::TlsStream<Box<dyn Socket>>;

pub struct Network {
    client: reqwest::Client,
    pairing_routes: std::sync::Mutex<Option<routes::PairingRoutes>>,
    policy: Arc<ProxyPolicy>,
    tls: Arc<rustls::ClientConfig>,
}

const UPDATE_IDLE: Duration = Duration::from_secs(5);

fn update_stall() -> Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "Update stalled for 5s").into()
}

fn update_transport(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "Update request timed out").into()
    } else {
        // Never include the signed redirect URL or proxy details.
        std::io::Error::other("Update transport failed").into()
    }
}

fn validate_update_target(url: &Url, was_https: &mut bool) -> Result<()> {
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err(Error::message("Invalid native update URL"));
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(host)) => host == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(host)) => host == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback && !*was_https) {
        return Err(Error::message(
            "Native updates require HTTPS, except for loopback fixtures",
        ));
    }
    *was_https |= url.scheme() == "https";
    Ok(())
}

pub(crate) fn env_prefer_lower(lower: &str, upper: &str) -> Result<Option<String>> {
    for name in [lower, upper] {
        if let Some(value) = std::env::var_os(name) {
            let value = value
                .into_string()
                .map_err(|_| Error::message(format!("Invalid local {name} setting")))?;
            return Ok((!value.is_empty()).then_some(value));
        }
    }
    Ok(None)
}

fn tls_config(ca_file: Option<&Path>) -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    let certificates = rustls_native_certs::load_native_certs();
    let _ = roots.add_parsable_certificates(certificates.certs);
    if let Some(path) = ca_file {
        let file = std::fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(Error::message("Local CA bundle exceeds 4 MiB"));
        }
        let mut count = 0;
        for certificate in CertificateDer::pem_slice_iter(&bytes) {
            let certificate = certificate.map_err(|_| Error::message("Invalid local CA bundle"))?;
            roots
                .add(certificate)
                .map_err(|_| Error::message("Invalid local CA certificate"))?;
            count += 1;
        }
        if count == 0 {
            return Err(Error::message("Local CA bundle contains no certificates"));
        }
    }
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::message("Unable to configure TLS protocol versions"))
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
}

impl Network {
    pub fn from_env() -> Result<Self> {
        Self::from_env_with_connect_timeout(Duration::from_secs(15))
    }

    pub(crate) fn for_update(proxy: Option<String>, no: &str) -> Result<Self> {
        let ca = std::env::var_os("RDH_CA_BUNDLE").filter(|value| !value.is_empty());
        Self::with_connect_timeout(
            None,
            proxy,
            no,
            ca.as_deref().map(Path::new),
            Duration::from_secs(5),
        )
    }

    fn from_env_with_connect_timeout(connect_timeout: Duration) -> Result<Self> {
        let enabled = std::env::var_os("RDH_USE_ENV_PROXY").is_some_and(|value| value == "1");
        let (http, https, no) = if enabled {
            (
                env_prefer_lower("http_proxy", "HTTP_PROXY")?,
                env_prefer_lower("https_proxy", "HTTPS_PROXY")?,
                env_prefer_lower("no_proxy", "NO_PROXY")?.unwrap_or_default(),
            )
        } else {
            (None, None, String::new())
        };
        let ca = std::env::var_os("RDH_CA_BUNDLE").filter(|value| !value.is_empty());
        Self::with_connect_timeout(
            http,
            https,
            &no,
            ca.as_deref().map(Path::new),
            connect_timeout,
        )
    }

    pub fn new(
        http: Option<String>,
        https: Option<String>,
        no: &str,
        ca_file: Option<&Path>,
    ) -> Result<Self> {
        Self::with_connect_timeout(http, https, no, ca_file, Duration::from_secs(15))
    }

    fn with_connect_timeout(
        http: Option<String>,
        https: Option<String>,
        no: &str,
        ca_file: Option<&Path>,
        connect_timeout: Duration,
    ) -> Result<Self> {
        let policy = Arc::new(ProxyPolicy::new(http, https, no)?);
        let tls = tls_config(ca_file)?;
        let client = Self::http_client(&policy, &tls, connect_timeout)?;
        Ok(Self {
            client,
            policy,
            tls: Arc::new(tls),
            pairing_routes: std::sync::Mutex::new(None),
        })
    }

    fn http_client(
        policy: &Arc<ProxyPolicy>,
        tls: &rustls::ClientConfig,
        connect_timeout: Duration,
    ) -> Result<reqwest::Client> {
        let proxy_policy = Arc::clone(policy);
        reqwest::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::custom(move |target| {
                proxy_policy.proxy_for_http(target)
            }))
            .use_preconfigured_tls(tls.clone())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .connect_timeout(connect_timeout)
            .build()
            .map_err(|error| {
                Error::message(format!(
                    "Unable to initialize network client: {}",
                    error.without_url()
                ))
            })
    }

    pub(crate) fn json_post(
        &self,
        origin: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::RequestBuilder> {
        let url = Url::parse(origin)
            .and_then(|url| url.join(path))
            .map_err(|_| Error::message("Invalid Hub endpoint"))?;
        Ok(self.client.post(url).json(body))
    }

    pub async fn post_json(
        &self,
        origin: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response> {
        self.json_post(origin, path, body)?
            .send()
            .await
            .map_err(|error| Error::message(format!("Hub request failed: {}", error.without_url())))
    }

    pub async fn assign(
        &self,
        origin: &str,
        token: &str,
        request: &crate::cluster::AssignmentRequest<'_>,
    ) -> std::result::Result<crate::cluster::Assignment, AssignmentError> {
        self.assign_routed(origin, token, request, false).await
    }

    pub(crate) async fn assign_routed(
        &self,
        origin: &str,
        token: &str,
        request: &crate::cluster::AssignmentRequest<'_>,
        probe: bool,
    ) -> std::result::Result<crate::cluster::Assignment, AssignmentError> {
        self.assign_session(origin, token, request, probe)
            .await
            .map(|(assigned, _)| assigned)
    }

    // Handshake with at most one already-probed Core while the Hub selects
    // the real target. No WebSocket, device identifier or ticket is sent yet.
    async fn preconnect(&self, hint: &WarmTarget) -> Option<WarmSocket> {
        if hint.url.scheme() != "https" || self.policy.intercept(&hint.url).ok()?.is_some() {
            return None;
        }
        let server_name =
            ServerName::try_from(hint.url.host_str()?.trim_matches(['[', ']']).to_owned()).ok()?;
        let tcp = self.dial(&hint.url, hint.ip).await.ok()?;
        tokio_rustls::TlsConnector::from(self.tls.clone())
            .connect(server_name, tcp)
            .await
            .ok()
    }

    pub(crate) async fn assign_session(
        &self,
        origin: &str,
        token: &str,
        request: &crate::cluster::AssignmentRequest<'_>,
        probe: bool,
    ) -> std::result::Result<(crate::cluster::Assignment, Option<WarmSocket>), AssignmentError>
    {
        let started = tokio::time::Instant::now();
        let mut hint = None;
        let mut body = serde_json::to_value(request)
            .map_err(|_| AssignmentError::Unavailable("Invalid assignment request"))?;
        let mut candidates_timed_out = false;
        if probe {
            let routes = if let Some(mut samples) = self.take_pairing_routes(origin) {
                hint = samples.first_mut().and_then(|s| s.target.take());
                samples
            } else {
                match self.routes(origin, token, request).await {
                    Ok(samples) => samples,
                    Err(error) => {
                        candidates_timed_out = matches!(error, Error::Io(source) if source.kind() == std::io::ErrorKind::TimedOut);
                        Vec::new()
                    }
                }
            };
            if !routes.is_empty() {
                if crate::cli::verbose() {
                    eprintln!("Core connection samples: {}", serde_json::json!(routes));
                }
                body["route_samples"] = serde_json::json!(routes);
            }
        }
        let assigning = tokio::time::Instant::now();
        let assignment = self.assign_body(origin, token, request, body, candidates_timed_out);
        tokio::pin!(assignment);
        let (result, prepared) = if let Some(hint) = hint {
            // Never wait for a speculative connection after assignment.
            tokio::select! {
                biased;
                result = &mut assignment => (result, None),
                stream = self.preconnect(&hint) => {
                    let result = assignment.await;
                    let prepared = stream.filter(|_| assigning.elapsed() < Duration::from_secs(3)
                        && result.as_ref().is_ok_and(|a| hint.matches(origin, a)));
                    (result, prepared)
                }
            }
        } else {
            (assignment.await, None)
        };
        if crate::cli::verbose() {
            eprintln!(
                "Connection timing: probes_ms={} assign_ms={} assigned={}",
                (assigning - started).as_millis(),
                assigning.elapsed().as_millis(),
                result.is_ok()
            );
        }
        result.map(|assigned| (assigned, prepared))
    }

    pub(crate) async fn return_assignment(
        &self,
        origin: &str,
        token: &str,
        request: &crate::cluster::AssignmentRequest<'_>,
        preferred: &str,
    ) -> std::result::Result<crate::cluster::Assignment, AssignmentError> {
        let mut body = serde_json::json!(request);
        body["preferred_node_id"] = serde_json::json!(preferred);
        self.assign_body(origin, token, request, body, false).await
    }

    async fn assign_body(
        &self,
        origin: &str,
        token: &str,
        request: &crate::cluster::AssignmentRequest<'_>,
        mut body: serde_json::Value,
        candidates_timed_out: bool,
    ) -> std::result::Result<crate::cluster::Assignment, AssignmentError> {
        let url = url::Url::parse(origin)
            .and_then(|url| url.join("/agent/assign"))
            .map_err(|_| AssignmentError::Unavailable("Invalid discovery URL"))?;
        let send = |client: &reqwest::Client, payload: &serde_json::Value| {
            client
                .post(url.clone())
                .header("x-rdh-agent-transport", "direct-ip-v2")
                .bearer_auth(token)
                .json(payload)
                .send()
        };
        let unavailable = |error: reqwest::Error| {
            AssignmentError::Unavailable(match (error.is_connect(), error.is_timeout()) {
                (true, true) => "Hub connection timed out during discovery",
                (true, false) => "Hub connection failed during discovery",
                (false, true) => "Cluster discovery response timed out",
                _ => "Cluster discovery unavailable",
            })
        };
        // A cold, stalled candidate fetch leaves no reusable connection.
        // Only retry an actual connection timeout, before HTTP was sent.
        let fast = candidates_timed_out
            .then(|| Self::http_client(&self.policy, &self.tls, Duration::from_secs(3)))
            .and_then(Result::ok);
        let first = send(fast.as_ref().unwrap_or(&self.client), &body).await;
        let mut response = match first {
            Err(err) if fast.is_some() && err.is_connect() && err.is_timeout() => {
                if crate::cli::verbose() { eprintln!("Connection timing: discovery connect timed out, retrying with normal budget"); }
                send(&self.client, &body).await
            }
            other => other,
        }.map_err(unavailable)?;
        // Discovery can reach an older Gate during a rolling upgrade.
        if response.status().as_u16() == 400 && body.get("route_samples").is_some() {
            body.as_object_mut().unwrap().remove("route_samples");
            response = send(&self.client, &body).await.map_err(unavailable)?;
        }
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Err(AssignmentError::Unauthorized(status));
        }
        if !response.status().is_success() {
            if status == 503
                && request.previous_connection.is_some()
                && Self::response_json(response)
                    .await
                    .is_ok_and(|body| body["error"].as_str() == Some("cluster_reconnect_stale"))
            {
                return Err(AssignmentError::StaleReconnect);
            }
            return Err(AssignmentError::Unavailable(
                "Cluster assignment unavailable",
            ));
        }
        let value = Self::response_json(response)
            .await
            .map_err(|_| AssignmentError::Unavailable("Invalid cluster discovery response"))?;
        serde_json::from_value(value)
            .map_err(|_| AssignmentError::Unavailable("Invalid cluster assignment"))
    }

    pub(crate) async fn agent_request(
        &self,
        origin: &str,
        path: &str,
        token: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = Url::parse(origin)
            .and_then(|url| url.join(path))
            .map_err(|_| Error::message("Invalid Hub endpoint"))?;
        let response = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                Error::message(format!("Hub request failed: {}", error.without_url()))
            })?;
        if !response.status().is_success() {
            return Err(Error::message(format!(
                "Hub lifecycle request failed (HTTP {})",
                response.status().as_u16()
            )));
        }
        Self::response_json(response).await
    }

    pub(crate) async fn binding_missing(
        &self,
        config: &crate::config::DeviceConfig,
    ) -> Result<bool> {
        let value = self
            .agent_request(
                config
                    .discovery_url
                    .as_deref()
                    .unwrap_or(&config.gateway_url),
                "/api/agent/status",
                &config.token,
                &serde_json::json!({"device_id":config.device_id}),
            )
            .await?;
        if value["device_id"] != config.device_id {
            return Err(Error::message(
                "Hub returned another device's binding status",
            ));
        }
        match value["state"].as_str() {
            Some("bound") => Ok(false),
            Some("unbound") => Ok(true),
            _ => Err(Error::message("Invalid Hub binding status")),
        }
    }

    /// Download update metadata or a binary without device credentials. Each
    /// redirect is checked independently; HTTPS cannot downgrade to HTTP.
    pub(crate) async fn get_update(
        &self,
        initial: &Url,
        limit: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.get_update_reporting(initial, limit, timeout, |_, _| {})
            .await
    }

    pub(crate) async fn get_update_reporting(
        &self,
        initial: &Url,
        limit: usize,
        timeout: Duration,
        mut progress: impl FnMut(usize, Option<u64>),
    ) -> Result<Vec<u8>> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut url = initial.clone();
        let mut was_https = false;
        for redirects in 0..=5 {
            validate_update_target(&url, &mut was_https)?;
            let remaining = deadline
                .checked_duration_since(tokio::time::Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| Error::message("Native update download timed out"))?;
            let request = self
                .client
                .get(url.clone())
                .header(
                    header::USER_AGENT,
                    concat!("rdh/", env!("CARGO_PKG_VERSION")),
                )
                .timeout(remaining);
            // A TCP connection alone is not progress. This also bounds TLS,
            // proxy CONNECT and waiting for response headers on redirects.
            let mut response = tokio::time::timeout(UPDATE_IDLE.min(remaining), request.send())
                .await
                .map_err(|_| update_stall())?
                .map_err(update_transport)?;
            if response.status().is_redirection() {
                if redirects == 5 {
                    return Err(Error::message("Too many native update redirects"));
                }
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| Error::message("Invalid native update redirect"))?;
                url = url
                    .join(location)
                    .map_err(|_| Error::message("Invalid native update redirect"))?;
                continue;
            }
            if matches!(response.status().as_u16(), 502..=504) {
                return Err(std::io::Error::other("Release gateway unavailable").into());
            }
            if !response.status().is_success() {
                return Err(Error::message(format!(
                    "Native update request failed (HTTP {})",
                    response.status().as_u16()
                )));
            }
            if response
                .content_length()
                .is_some_and(|bytes| bytes > limit as u64)
            {
                return Err(Error::message(
                    "Native update download exceeds its size limit",
                ));
            }
            let total = response.content_length();
            progress(0, total);
            let mut bytes = Vec::new();
            while let Some(chunk) = tokio::time::timeout(UPDATE_IDLE, response.chunk())
                .await
                .map_err(|_| update_stall())?
                .map_err(update_transport)?
            {
                if bytes.len().saturating_add(chunk.len()) > limit {
                    return Err(Error::message(
                        "Native update download exceeds its size limit",
                    ));
                }
                bytes.extend_from_slice(&chunk);
                progress(bytes.len(), total);
            }
            return Ok(bytes);
        }
        Err(Error::message("Too many native update redirects"))
    }

    pub async fn response_json(mut response: reqwest::Response) -> Result<serde_json::Value> {
        const MAX_RESPONSE: usize = 64 * 1024;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE as u64)
        {
            return Err(Error::message("Hub response exceeds 64 KiB"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            Error::Io(std::io::Error::other(format!(
                "Hub response failed: {}",
                error.without_url()
            )))
        })? {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE {
                return Err(Error::message("Hub response exceeds 64 KiB"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn websocket(
        &self,
        origin: &str,
        device_id: &str,
        token: &str,
    ) -> std::result::Result<WebSocket, WebSocketError> {
        self.websocket_at(origin, None, device_id, token).await
    }

    async fn dial(
        &self,
        target: &Url,
        connect_ip: Option<std::net::IpAddr>,
    ) -> std::result::Result<Box<dyn Socket>, WebSocketError> {
        let proxy = self
            .policy
            .intercept(target)
            .map_err(|_| WebSocketError::Network("Invalid network destination".into()))?;
        let stream = if let Some(proxy) = proxy {
            let mut dial_target = target.clone();
            if let Some(ip) = connect_ip {
                dial_target
                    .set_ip_host(ip)
                    .map_err(|_| WebSocketError::Network("Invalid direct Core address".into()))?;
            }
            self.proxy_tunnel(&dial_target, &proxy).await?
        } else {
            let host = target
                .host_str()
                .ok_or_else(|| WebSocketError::Network("Invalid Hub host".into()))?;
            let port = target
                .port_or_known_default()
                .ok_or_else(|| WebSocketError::Network("Invalid Hub port".into()))?;
            let host = host.trim_start_matches('[').trim_end_matches(']');
            let connected = match connect_ip {
                Some(ip) => TcpStream::connect(std::net::SocketAddr::new(ip, port)).await,
                None => {
                    let addresses = tokio::net::lookup_host((host, port))
                        .await
                        .map_err(|_| WebSocketError::Network("Gateway DNS lookup failed".into()))?
                        .collect::<Vec<_>>();
                    TcpStream::connect(addresses.as_slice()).await
                }
            };
            let stream = connected
                .map_err(|_| WebSocketError::Network("Gateway connection failed".into()))?;
            enable_websocket_nodelay(&stream);
            Box::new(stream) as Box<dyn Socket>
        };
        Ok(stream)
    }

    pub async fn websocket_at(
        &self,
        origin: &str,
        connect_ip: Option<std::net::IpAddr>,
        device_id: &str,
        token: &str,
    ) -> std::result::Result<WebSocket, WebSocketError> {
        self.websocket_prepared(origin, connect_ip, device_id, token, None)
            .await
    }

    pub(crate) async fn websocket_prepared(
        &self,
        origin: &str,
        connect_ip: Option<std::net::IpAddr>,
        device_id: &str,
        token: &str,
        prepared: Option<WarmSocket>,
    ) -> std::result::Result<WebSocket, WebSocketError> {
        let mut destination =
            Url::parse(origin).map_err(|_| WebSocketError::Network("Invalid Hub URL".into()))?;
        if connect_ip.is_some_and(|ip| {
            destination.scheme() != "https" || ip.is_unspecified() || ip.is_multicast()
        }) {
            return Err(WebSocketError::Network(
                "Invalid direct Core address".into(),
            ));
        }
        destination.set_path(&format!("/agent/{device_id}"));
        let target = destination.clone();
        let scheme = if destination.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        destination
            .set_scheme(scheme)
            .map_err(|_| WebSocketError::Network("Invalid WebSocket scheme".into()))?;
        let mut request = destination
            .as_str()
            .into_client_request()
            .map_err(|_| WebSocketError::Network("Invalid WebSocket request".into()))?;
        let mut authorization = format!("Bearer {token}")
            .parse::<header::HeaderValue>()
            .map_err(|_| WebSocketError::Network("Invalid device credential".into()))?;
        authorization.set_sensitive(true);
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, authorization);
        let config = WebSocketConfig::default()
            .max_message_size(Some(2 * 1024 * 1024))
            .max_frame_size(Some(2 * 1024 * 1024))
            .max_write_buffer_size(4 * 1024 * 1024);
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            let handshake = if let Some(stream) = prepared {
                if crate::cli::verbose() {
                    eprintln!("Connection timing: core_tls_prepared=true");
                }
                tokio_tungstenite::client_async_with_config(
                    request,
                    MaybeTlsStream::Rustls(stream),
                    Some(config),
                )
                .await
            } else {
                let stream = self.dial(&target, connect_ip).await?;
                tokio_tungstenite::client_async_tls_with_config(
                    request,
                    stream,
                    Some(config),
                    Some(Connector::Rustls(Arc::clone(&self.tls))),
                )
                .await
            };
            let (socket, _) = handshake.map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response)
                    if matches!(response.status().as_u16(), 401 | 403) =>
                {
                    WebSocketError::Unauthorized(response.status().as_u16())
                }
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    WebSocketError::Network(format!(
                        "Gateway handshake failed (HTTP {})",
                        response.status().as_u16()
                    ))
                }
                tokio_tungstenite::tungstenite::Error::Tls(_) => {
                    WebSocketError::Network("Gateway TLS negotiation failed".into())
                }
                _ => WebSocketError::Network(
                    "Gateway connection failed (network or TLS error)".into(),
                ),
            })?;
            Ok(socket)
        })
        .await;
        result.unwrap_or_else(|_| {
            Err(WebSocketError::Network(
                "Gateway handshake timed out".into(),
            ))
        })
    }

    async fn proxy_tunnel(
        &self,
        target: &Url,
        proxy: &Intercept,
    ) -> std::result::Result<Box<dyn Socket>, WebSocketError> {
        let proxy_uri = proxy.uri();
        let proxy_host = proxy_uri
            .host()
            .ok_or_else(|| WebSocketError::Network("Invalid local proxy host".into()))?;
        let proxy_host = proxy_host.trim_start_matches('[').trim_end_matches(']');
        let proxy_scheme = proxy_uri.scheme_str().unwrap_or("http");
        let proxy_port =
            proxy_uri
                .port_u16()
                .unwrap_or(if proxy_scheme == "https" { 443 } else { 80 });
        let tcp = TcpStream::connect((proxy_host, proxy_port))
            .await
            .map_err(|_| WebSocketError::Network("Local proxy connection failed".into()))?;
        enable_websocket_nodelay(&tcp);
        let mut stream: Box<dyn Socket> = if proxy_scheme == "https" {
            let name = ServerName::try_from(proxy_host.to_owned())
                .map_err(|_| WebSocketError::Network("Invalid local proxy host".into()))?;
            let connector = tokio_rustls::TlsConnector::from(Arc::clone(&self.tls));
            Box::new(connector.connect(name, tcp).await.map_err(|_| {
                WebSocketError::Network("Local proxy TLS verification failed".into())
            })?)
        } else {
            Box::new(tcp)
        };
        let target_host = target
            .host_str()
            .ok_or_else(|| WebSocketError::Network("Invalid Hub host".into()))?;
        let target_port = target
            .port_or_known_default()
            .ok_or_else(|| WebSocketError::Network("Invalid Hub port".into()))?;
        let authority = if target_host.contains(':') && !target_host.starts_with('[') {
            format!("[{target_host}]:{target_port}")
        } else {
            format!("{target_host}:{target_port}")
        };
        let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(auth) = proxy.basic_auth() {
            request.push_str("Proxy-Authorization: ");
            request.push_str(
                auth.to_str().map_err(|_| {
                    WebSocketError::Network("Invalid local proxy credentials".into())
                })?,
            );
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|_| WebSocketError::Network("Local proxy CONNECT failed".into()))?;
        stream
            .flush()
            .await
            .map_err(|_| WebSocketError::Network("Local proxy CONNECT failed".into()))?;
        // Read exactly the header. Buffering beyond CRLFCRLF could consume bytes
        // belonging to the tunneled protocol and corrupt the TLS handshake.
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            if response.len() >= 16 * 1024 {
                return Err(WebSocketError::Network(
                    "Local proxy response is too large".into(),
                ));
            }
            let mut byte = [0];
            stream
                .read_exact(&mut byte)
                .await
                .map_err(|_| WebSocketError::Network("Local proxy CONNECT failed".into()))?;
            response.push(byte[0]);
        }
        let line = response
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        let line = std::str::from_utf8(line)
            .map_err(|_| WebSocketError::Network("Invalid local proxy response".into()))?;
        let mut fields = line.split_whitespace();
        let protocol = fields.next().unwrap_or("");
        let status = fields
            .next()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        if !matches!(protocol, "HTTP/1.0" | "HTTP/1.1") || !(200..300).contains(&status) {
            return Err(WebSocketError::Network(format!(
                "Local proxy CONNECT rejected (HTTP {status})"
            )));
        }
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_rules_are_explicit_and_shared() {
        let policy = ProxyPolicy::new(
            Some("http://u:p@127.0.0.1:3128".into()),
            None,
            "localhost,127.0.0.1,.example.org",
        )
        .unwrap();
        assert!(
            policy
                .proxy_for_http(&Url::parse("http://127.0.0.1:8000").unwrap())
                .is_none()
        );
        assert!(
            policy
                .proxy_for_http(&Url::parse("http://host.example.org").unwrap())
                .is_none()
        );
        assert!(
            policy
                .proxy_for_http(&Url::parse("http://different.example").unwrap())
                .is_some()
        );
        assert!(
            policy
                .proxy_for_http(&Url::parse("https://different.example").unwrap())
                .is_none()
        );
        assert!(ProxyPolicy::new(Some("socks5://example.com".into()), None, "").is_err());
    }

    #[tokio::test]
    async fn update_downloads_are_bounded_credential_free_and_reject_unsafe_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).await.unwrap();
                    bytes.push(byte[0]);
                }
                let request = String::from_utf8(bytes).unwrap();
                let response = if request.starts_with("GET /redirect ") {
                    "HTTP/1.1 302 Found\r\nLocation: /payload\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if request.starts_with("GET /payload ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc"
                } else if request.starts_with("GET /oversize ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nabcde"
                } else {
                    "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(request);
            }
            requests
        });
        let network = Network::new(None, None, "", None).unwrap();
        let url = |path: &str| Url::parse(&format!("http://{address}/{path}")).unwrap();
        assert_eq!(
            network
                .get_update(&url("redirect"), 3, Duration::from_secs(5))
                .await
                .unwrap(),
            b"abc"
        );
        assert!(
            network
                .get_update(&url("oversize"), 4, Duration::from_secs(5))
                .await
                .is_err()
        );
        assert!(
            network
                .get_update(&url("escape"), 16, Duration::from_secs(5))
                .await
                .is_err()
        );
        for request in server.await.unwrap() {
            let request = request.to_ascii_lowercase();
            assert!(!request.contains("authorization:"));
        }
        let mut secure = false;
        validate_update_target(
            &Url::parse("https://example.test/index").unwrap(),
            &mut secure,
        )
        .unwrap();
        assert!(validate_update_target(&url("payload"), &mut secure).is_err());
        assert!(
            validate_update_target(
                &Url::parse("https://user:secret@example.test/").unwrap(),
                &mut false
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn connect_sends_only_proxy_credentials_before_the_tls_tunnel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                bytes.push(byte[0]);
            }
            socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(bytes).unwrap()
        });
        let network = Network::new(
            None,
            Some(format!("http://proxy-user:proxy-password@127.0.0.1:{port}")),
            "",
            None,
        )
        .unwrap();
        let result = network
            .websocket(
                "https://unresolvable.invalid",
                "device",
                "device-token-secret-value-000000000000",
            )
            .await;
        assert!(matches!(result, Err(WebSocketError::Network(_))));
        let request = server.await.unwrap();
        assert!(request.starts_with("CONNECT unresolvable.invalid:443 HTTP/1.1\r\n"));
        assert!(
            request.contains("Proxy-Authorization: Basic cHJveHktdXNlcjpwcm94eS1wYXNzd29yZA==\r\n")
        );
        assert!(!request.contains("device-token-secret"));
        assert!(!request.contains("\r\nAuthorization:"));
    }

    #[tokio::test]
    async fn direct_ip_connect_uses_numeric_authority_without_device_credentials() {
        for (ip, authority) in [
            ("192.0.2.10", "192.0.2.10:8443"),
            ("2001:db8::10", "[2001:db8::10]:8443"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).await.unwrap();
                    bytes.push(byte[0]);
                }
                socket
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                String::from_utf8(bytes).unwrap()
            });
            let network = Network::new(None, Some(format!("http://{address}")), "", None).unwrap();
            assert!(
                network
                    .websocket_at(
                        "https://unresolvable.invalid:8443",
                        Some(ip.parse().unwrap()),
                        "device",
                        "secret-device-credential"
                    )
                    .await
                    .is_err()
            );
            let request = server.await.unwrap();
            assert!(request.starts_with(&format!("CONNECT {authority} HTTP/1.1\r\n")));
            assert!(
                !request.contains("secret-device") && !request.contains("unresolvable.invalid")
            );
        }
    }
}
