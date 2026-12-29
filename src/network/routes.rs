//! Optional measurements for a fresh assignment. No credentials go to a probe.
use super::*;
use crate::cluster::{AssignmentRequest, identifier};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout};

#[derive(Deserialize)]
struct Candidate {
    node_id: String,
    boot_id: String,
    agent_url: String,
    connect_ip: Option<std::net::IpAddr>,
}

pub(super) struct PairingRoutes {
    origin: String,
    measured: Instant,
    samples: Vec<Sample>,
}

#[derive(Serialize)]
pub(super) struct Sample {
    // Only locally verified probe destinations are eligible for a TLS warmup.
    #[serde(skip)]
    pub(super) target: Option<WarmTarget>,
    node_id: String,
    boot_id: String,
    connect_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    rtt_ms: Option<u32>,
}

impl Network {
    async fn measure(&self, discovery: &str, c: Candidate, rtt: bool) -> Option<Sample> {
        if !identifier(&c.node_id) || !identifier(&c.boot_id) {
            return None;
        }
        let mut target = Url::parse(&c.agent_url).ok()?;
        let scheme = match target.scheme() {
            "wss" => "https",
            "ws" if discovery.starts_with("http://") && c.connect_ip.is_none() => "http",
            _ => return None,
        };
        target.set_scheme(scheme).ok()?;
        crate::config::validate_gateway(target.as_str()).ok()?;
        if c.connect_ip
            .is_some_and(|ip| ip.is_unspecified() || ip.is_multicast())
        {
            return None;
        }
        let start = Instant::now();
        let mut stream = self.dial(&target, c.connect_ip).await.ok()?;
        if rtt {
            use futures_util::SinkExt;
            use tokio_tungstenite::tungstenite::Message;
            let url = Url::parse(&c.agent_url)
                .ok()?
                .join("/agent/cluster/probe")
                .ok()?;
            let mut req = url.as_str().into_client_request().ok()?;
            let nonce = crate::random::hex_token::<16>().ok()?;
            req.headers_mut().insert("x-rdh-probe", nonce.parse().ok()?);
            req.headers_mut()
                .insert("x-rdh-probe-rtt", "1".parse().ok()?);
            // A single WSS origin can serve both local upgrade slots. The
            // returned identity, boot and nonce must still match the candidate.
            req.headers_mut()
                .insert("x-rdh-probe-node", c.node_id.parse().ok()?);
            let config = WebSocketConfig::default()
                .max_message_size(Some(1024))
                .max_frame_size(Some(1024));
            let (mut ws, _) = tokio_tungstenite::client_async_tls_with_config(
                req,
                stream,
                Some(config),
                Some(Connector::Rustls(Arc::clone(&self.tls))),
            )
            .await
            .ok()?;
            let Message::Text(body) = ws.next().await?.ok()? else {
                return None;
            };
            let hello: serde_json::Value = serde_json::from_str(&body).ok()?;
            if hello["service"] != "rdh-core"
                || hello["node_id"] != c.node_id
                || hello["boot_id"] != c.boot_id
                || hello["nonce"] != nonce
            {
                return None;
            }
            let connect_ms = start.elapsed().as_millis().clamp(1, 1500) as u32;
            let sent = Instant::now();
            ws.send(Message::Text(nonce.clone().into())).await.ok()?;
            let Message::Text(echo) = ws.next().await?.ok()? else {
                return None;
            };
            if echo.as_str() != nonce {
                return None;
            }
            return Some(Sample {
                target: (scheme == "https").then(|| WarmTarget {
                    node: c.node_id.clone(),
                    boot: c.boot_id.clone(),
                    url: target,
                    ip: c.connect_ip,
                }),
                node_id: c.node_id,
                boot_id: c.boot_id,
                connect_ms,
                rtt_ms: Some(sent.elapsed().as_millis().clamp(1, 1500) as u32),
            });
        }
        if scheme == "https" {
            let name = target.host_str()?.trim_matches(['[', ']']).to_owned();
            let name = ServerName::try_from(name).ok()?;
            stream = Box::new(
                tokio_rustls::TlsConnector::from(self.tls.clone())
                    .connect(name, stream)
                    .await
                    .ok()?,
            );
        }
        let authority = &target[url::Position::BeforeHost..url::Position::AfterPort];
        stream
            .write_all(
                format!("GET /readyz HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .ok()?;
        stream.flush().await.ok()?;
        let mut status = [0; 13];
        stream.read_exact(&mut status).await.ok()?;
        if &status != b"HTTP/1.1 200 " && &status != b"HTTP/1.0 200 " {
            return None;
        }
        Some(Sample {
            target: None,
            node_id: c.node_id,
            boot_id: c.boot_id,
            rtt_ms: None,
            connect_ms: start.elapsed().as_millis().clamp(1, 1500) as u32,
        })
    }

    pub(crate) async fn return_rtt(
        &self,
        origin: &str,
        token: &str,
        current: &crate::cluster::Identity,
        old: &crate::cluster::Identity,
    ) -> Option<(u32, u32, String)> {
        let attempt = crate::random::hex_token::<16>().ok()?;
        let request = AssignmentRequest {
            device_id: &current.device_id,
            instance_id: &current.instance_id,
            attempt_id: &attempt,
            failed_assignment_id: None,
            previous_connection: None,
        };
        let samples = self
            .route_pair(origin, token, &request, Some((current, old)))
            .await
            .ok()?;
        let here = samples
            .iter()
            .find(|s| s.node_id == current.node_id && s.boot_id == current.boot_id)?;
        let there = samples
            .iter()
            .find(|s| s.node_id == old.node_id && s.boot_id != old.boot_id)?;
        Some((here.rtt_ms?, there.rtt_ms?, there.boot_id.clone()))
    }

    pub(super) async fn routes(
        &self,
        origin: &str,
        token: &str,
        request: &AssignmentRequest<'_>,
    ) -> Result<Vec<Sample>> {
        self.route_pair(origin, token, request, None).await
    }
    async fn route_pair(
        &self,
        origin: &str,
        token: &str,
        request: &AssignmentRequest<'_>,
        pair: Option<(&crate::cluster::Identity, &crate::cluster::Identity)>,
    ) -> Result<Vec<Sample>> {
        let url = Url::parse(origin)
            .and_then(|u| u.join("/agent/candidates"))
            .map_err(|_| Error::message("Invalid discovery URL"))?;
        // Candidate discovery is read-only. Never attach a prior connection or failure report.
        let body = serde_json::json!({
            "attempt_id":request.attempt_id,
            "instance_id":request.instance_id,
            "device_id":request.device_id
        });
        let pending = self
            .client
            .post(url)
            .header("x-rdh-agent-transport", "direct-ip-v2")
            .header("accept", "application/vnd.rdh.core-probes+json;version=2")
            .bearer_auth(token)
            .json(&body);
        let pending = if let Some((here, prior)) = pair {
            pending.header(
                "x-rdh-return-pair",
                format!("{},{}", here.node_id, prior.node_id),
            )
        } else {
            pending
        };
        let reply = timeout(Duration::from_millis(900), async {
            let response = pending.send().await.ok()?.error_for_status().ok()?;
            Self::response_json(response).await.ok()
        })
        .await
        .map_err(|_| Error::Io(std::io::ErrorKind::TimedOut.into()))?
        .ok_or_else(|| Error::message("Core candidates unavailable"))?;
        let rtt = reply["probe_version"] == 2;
        if reply["version"] != 1 || (!rtt && reply["probe_version"] != 1) {
            return Err(Error::message(
                "This Gate does not offer direct Core probes",
            ));
        }
        let mut candidates: Vec<Candidate> = serde_json::from_value(reply["candidates"].clone())
            .map_err(|_| Error::message("Invalid Core candidates"))?;
        let limit = if rtt { 4 } else { 3 };
        if candidates.len() > limit {
            return Err(Error::message("Too many Core candidates"));
        }
        if let Some((current, old)) = pair {
            if !rtt
                || !candidates
                    .iter()
                    .any(|c| c.node_id == old.node_id && c.boot_id != old.boot_id)
            {
                return Ok(Vec::new());
            }
            candidates.retain(|c| c.node_id == current.node_id || c.node_id == old.node_id);
        }
        let mut probes = stream::iter(candidates)
            .map(|c| self.measure(origin, c, rtt))
            .buffer_unordered(limit);
        let mut samples = Vec::new();
        let _ = timeout(
            Duration::from_millis(if rtt { 1600 } else { 1100 }),
            async {
                while let Some(sample) = probes.next().await {
                    if let Some(sample) = sample {
                        samples.push(sample);
                    }
                }
            },
        )
        .await;
        Ok(samples)
    }
}

// Pair before a binding exists. Only send latency samples to the Hub that
// issued the catalog. The probe never receives a token or device description.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Region {
    cell_id: String,
    node_id: String,
    boot_id: String,
    agent_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    connect_ip: Option<std::net::IpAddr>,
}

#[derive(Serialize)]
struct Timing<'a> {
    cell_id: &'a str,
    node_id: &'a str,
    boot_id: &'a str,
    rtt_ms: u32,
}

enum CatalogPage {
    Changed,
    Data(serde_json::Value),
}

impl Network {
    async fn pairing_page(&self, url: &Url, cursor: &str, cold: bool) -> Option<CatalogPage> {
        let fetch = || async {
            let response = self
                .client
                .get(url.clone())
                .header("x-rdh-pair-page", cursor)
                .send()
                .await
                .ok()?;
            if response.status().as_u16() == 409 {
                return Some(CatalogPage::Changed);
            }
            Self::response_json(response.error_for_status().ok()?)
                .await
                .ok()
                .map(CatalogPage::Data)
        };
        if !cold {
            return fetch().await;
        }
        // A stalled first GET may have received headers but no body. Keep the
        // original alive and race one extra read within the same catalog deadline.
        let original = fetch();
        tokio::pin!(original);
        if let Ok(answer) = timeout(Duration::from_secs(2), &mut original).await {
            return answer;
        }
        let extra = fetch();
        tokio::pin!(extra);
        tokio::select! {
            result=&mut original => if result.is_some() {result} else {extra.await},
            result=&mut extra => if result.is_some() {result} else {original.await},
        }
    }
    async fn pairing_regions(&self, origin: &str) -> Option<Vec<Region>> {
        let url = Url::parse(origin).ok()?.join("/api/pair/regions").ok()?;
        // The first request on a new installation includes DNS and a cold TLS
        // handshake. Keep its deadline separate from the parallel WSS probes.
        timeout(Duration::from_secs(6), async {
            use sha2::{Digest, Sha256};
            for attempt in 0..2 {
                let mut regions = Vec::new();
                let mut tag = String::new();
                let mut version = None;
                let mut seen = std::collections::HashSet::new();
                loop {
                    let cursor = format!("{}:{}", regions.len(), tag);
                    let cold = attempt == 0 && regions.is_empty();
                    let CatalogPage::Data(reply) = self.pairing_page(&url, &cursor, cold).await?
                    else {
                        break;
                    };
                    let page: Vec<Region> =
                        serde_json::from_value(reply["candidates"].clone()).ok()?;
                    if page.iter().any(|r| {
                        !identifier(&r.cell_id)
                            || !identifier(&r.node_id)
                            || !identifier(&r.boot_id)
                            || !seen.insert((
                                r.cell_id.clone(),
                                r.node_id.clone(),
                                r.boot_id.clone(),
                            ))
                    }) {
                        return None;
                    }
                    if reply["version"] == 1 && regions.is_empty() && page.len() <= 8 {
                        return Some(page);
                    }
                    let total = usize::try_from(reply["total"].as_u64()?).ok()?;
                    let digest = reply["digest"].as_str()?;
                    let revision = reply["revision"].as_u64()?;
                    if reply["version"] != 2
                        || reply["offset"] != regions.len()
                        || page.len() > 32
                        || (page.is_empty() && total != 0)
                        || digest.len() != 64
                        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
                        || regions.len() + page.len() > total
                    {
                        return None;
                    }
                    if let Some(meta) = version {
                        if meta != (revision, total) || tag != digest {
                            break;
                        }
                    } else {
                        version = Some((revision, total));
                        tag = digest.to_owned()
                    }
                    regions.extend(page);
                    if regions.len() == total {
                        let hash = Sha256::digest(serde_json::to_vec(&regions).ok()?);
                        if format!("{hash:x}") != tag {
                            return None;
                        }
                        return Some(regions);
                    }
                }
            }
            None
        })
        .await
        .ok()?
    }

    pub(super) fn take_pairing_routes(&self, origin: &str) -> Option<Vec<Sample>> {
        let cached = self.pairing_routes.lock().unwrap().take()?;
        (cached.origin == origin && cached.measured.elapsed() < Duration::from_secs(120))
            .then_some(cached.samples)
    }

    // Refresh in the background before the existing 120s expiry. Keep the
    // last good sample if an approval arrives midway through a refresh.
    pub(crate) async fn maintain_pairing_routes(&self, origin: &str) {
        self.warm_pairing_routes(origin).await;
        loop {
            let wait = self
                .pairing_routes
                .lock()
                .unwrap()
                .as_ref()
                .filter(|cached| cached.origin == origin)
                .map(|cached| Duration::from_secs(95).saturating_sub(cached.measured.elapsed()))
                .unwrap_or(Duration::from_secs(30));
            tokio::time::sleep(wait.max(Duration::from_secs(15))).await;
            let _ = self.measure_pairing_routes(origin).await;
        }
    }

    pub(crate) async fn warm_pairing_routes(&self, origin: &str) {
        // A cold catalog can time out before the code is shown. Retry once
        // alongside the approval wait, never ahead of it or after it ends.
        if self
            .pairing_routes
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|cached| {
                cached.origin == origin && cached.measured.elapsed() < Duration::from_secs(120)
            })
        {
            return;
        }
        let _ = self.pairing_timings(origin).await;
    }

    pub(crate) async fn pairing_timings(&self, origin: &str) -> Option<String> {
        *self.pairing_routes.lock().unwrap() = None;
        self.measure_pairing_routes(origin).await
    }

    async fn measure_pairing_routes(&self, origin: &str) -> Option<String> {
        let mut regions = self.pairing_regions(origin).await?;
        if regions.is_empty() {
            return None;
        }
        // Do not systematically starve the last region on slow connections.
        if regions.len() > 16 {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .subsec_nanos() as usize
                % regions.len();
            regions.rotate_left(n);
        }
        let mut times: Vec<_> = regions.iter().map(|_| Vec::new()).collect();
        let _ = timeout(Duration::from_millis(2100), async {
            let mut jobs = Vec::new();
            for (r, samples) in regions.iter().zip(times.iter_mut()) {
                jobs.push(async move {
                    for _ in 0..3 {
                        let target = Candidate {
                            node_id: r.node_id.clone(),
                            boot_id: r.boot_id.clone(),
                            agent_url: r.agent_url.clone(),
                            connect_ip: r.connect_ip,
                        };
                        let Some(sample) = self.measure(origin, target, true).await else {
                            break;
                        };
                        samples.push(sample);
                    }
                });
            }
            let mut probes = stream::iter(jobs).buffer_unordered(16);
            while probes.next().await.is_some() {}
        })
        .await;
        let mut measured: Vec<_> = regions
            .iter()
            .zip(times)
            .filter_map(|(r, mut v)| {
                if v.is_empty() {
                    return None;
                }
                v.sort_unstable_by_key(|s| s.rtt_ms);
                let sample = v.swap_remove(v.len() / 2);
                Some((
                    Timing {
                        cell_id: &r.cell_id,
                        node_id: &r.node_id,
                        boot_id: &r.boot_id,
                        rtt_ms: sample.rtt_ms?,
                    },
                    sample,
                ))
            })
            .collect();
        if measured.is_empty() {
            return None;
        }
        measured.sort_by_key(|(s, _)| s.rtt_ms);
        // An older Router accepts at most eight RTT samples. Only the fastest
        // valid sample is used, the rest are fallbacks for a concurrent drain.
        measured.truncate(8);
        while !measured.is_empty() {
            let header =
                serde_json::to_string(&measured.iter().map(|(s, _)| s).collect::<Vec<_>>()).ok()?;
            if header.len() <= 4096 {
                // Reuse only the verified RTTs from this pairing. The Gate matches
                // node and boot IDs to its current roster and still assigns the Core.
                *self.pairing_routes.lock().unwrap() = Some(PairingRoutes {
                    origin: origin.to_owned(),
                    measured: Instant::now(),
                    samples: measured
                        .into_iter()
                        .take(4)
                        .map(|(_, sample)| sample)
                        .collect(),
                });
                return Some(header);
            }
            measured.pop();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::{Value, json};

    #[test]
    fn tls_warmup_requires_the_same_assignment_endpoint_and_identity() {
        let hint = WarmTarget {
            node: "alpha".into(),
            boot: "first".into(),
            url: Url::parse("https://core.example").unwrap(),
            ip: Some("192.0.2.12".parse().unwrap()),
        };
        let base = json!({"version":2,"access_ticket":"x".repeat(43),"assignment_id":"one",
            "node_id":"alpha","boot_id":"first","agent_url":"wss://core.example/",
            "connect_ip":"192.0.2.12","expires_at":5.0});
        let valid = |v| hint.matches("https://hub.example", &serde_json::from_value(v).unwrap());
        assert!(valid(base.clone()));
        for (field, wrong) in [
            ("agent_url", json!("wss://other.example/")),
            ("agent_url", json!("wss://core.example:9090/")),
            ("node_id", json!("beta")),
            ("boot_id", json!("replacement")),
            ("connect_ip", json!("192.0.2.13")),
            ("connect_ip", Value::Null),
            ("access_ticket", json!("invalid")),
        ] {
            let mut changed = base.clone();
            changed[field] = wrong;
            assert!(!valid(changed), "{field}");
        }
    }

    #[tokio::test]
    async fn pairing_retries_only_a_stalled_first_catalog_read() {
        use axum::{body::Body, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let requests = calls.clone();
        let server = Router::new().route(
            "/api/pair/regions",
            get(move |headers: axum::http::HeaderMap| {
                let n = requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(headers["x-rdh-pair-page"], "0:");
                    assert!(!headers.contains_key("authorization"));
                    if n == 0 {
                        return Body::from_stream(futures_util::stream::pending::<
                            std::io::Result<String>,
                        >());
                    }
                    Body::from(r#"{"version":1,"candidates":[]}"#)
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let network = Network::new(None, None, "", None).unwrap();
        assert!(
            timeout(Duration::from_secs(5), network.pairing_regions(&origin))
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(network.pairing_regions(&origin).await.unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        task.abort();
    }

    #[tokio::test]
    async fn pairing_catalog_pages_are_atomic() {
        use axum::routing::get;
        use sha2::{Digest, Sha256};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server=Router::new().route("/api/pair/regions",get(move |headers:axum::http::HeaderMap|async move{
            assert!(!headers.contains_key("authorization"));
            let (index,previous)=headers["x-rdh-pair-page"].to_str().unwrap().split_once(':').unwrap();
            let offset:usize=index.parse().unwrap();
            let entries:Vec<_>=(0..77).map(|i|Region{cell_id:format!("region-{i}"),node_id:"one".into(),boot_id:"boot".into(),agent_url:format!("ws://127.0.0.1:{}/",2000+i),connect_ip:None}).collect();
            let digest=format!("{:x}",Sha256::digest(serde_json::to_vec(&entries).unwrap()));
            assert!(offset==0 && previous.is_empty() || previous==digest);
            Json(json!({"version":2,"offset":offset,"revision":10,"digest":digest,"total":entries.len(),"candidates":&entries[offset..entries.len().min(offset+32)]}))
        }));
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let network = Network::new(None, None, "", None).unwrap();
        let entries = network
            .pairing_regions(&format!("http://{addr}"))
            .await
            .unwrap();
        assert_eq!(entries.len(), 77);
        assert_eq!(entries[76].cell_id, "region-76");
        task.abort();
    }

    #[tokio::test]
    async fn warm_probe_binds_identity_and_excludes_slow_upgrade() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        use axum::routing::get;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn echo(
            headers: axum::http::HeaderMap,
            ws: WebSocketUpgrade,
        ) -> axum::response::Response {
            assert!(!headers.contains_key("authorization"));
            let nonce = headers["x-rdh-probe"].to_str().unwrap().to_owned();
            assert_eq!(headers["x-rdh-probe-rtt"], "1");
            assert_eq!(headers["x-rdh-probe-node"], "one");
            tokio::time::sleep(Duration::from_millis(100)).await;
            ws.on_upgrade(move |mut stream| async move {
                let hello =
                    json!({"node_id":"one","boot_id":"boot","service":"rdh-core","nonce":nonce});
                stream
                    .send(Message::Text(hello.to_string().into()))
                    .await
                    .unwrap();
                if let Some(Ok(Message::Text(text))) = stream.recv().await {
                    stream.send(Message::Text(text)).await.unwrap();
                }
            })
        }
        let app = Router::new().route("/agent/cluster/probe", get(echo))
            .route("/api/pair/regions", get(move |headers:axum::http::HeaderMap| async move {
                assert!(!headers.contains_key("authorization"));
                // A cold discovery can take longer than a second even when
                // the candidate itself has a fast steady-state connection.
                tokio::time::sleep(Duration::from_millis(1350)).await;
                Json(json!({"version":1,"candidates":[
                    {"cell_id":"old","node_id":"one","boot_id":"stale","agent_url":format!("ws://{addr}/")},
                    {"cell_id":"near","node_id":"one","boot_id":"boot","agent_url":format!("ws://{addr}/")}
                ]}))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let net = Network::new(None, None, "", None).unwrap();
        let candidate = |boot: &str| Candidate {
            node_id: "one".into(),
            boot_id: boot.into(),
            agent_url: format!("ws://{addr}/"),
            connect_ip: None,
        };
        let sample = net
            .measure("http://localhost", candidate("boot"), true)
            .await
            .unwrap();
        assert!(sample.connect_ms >= 95);
        assert!(sample.rtt_ms.unwrap() < sample.connect_ms);
        assert!(
            net.measure("http://localhost", candidate("old"), true)
                .await
                .is_none()
        );
        let raw = net
            .pairing_timings(&format!("http://{addr}"))
            .await
            .unwrap();
        let samples: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0]["cell_id"], "near");
        assert_eq!(samples[0]["boot_id"], "boot");
        assert!(samples[0].get("agent_url").is_none());
        assert!(samples[0]["rtt_ms"].as_u64().unwrap() < 100);
        let origin = format!("http://{addr}");
        net.warm_pairing_routes(&origin).await;
        let reused = net.take_pairing_routes(&origin).unwrap();
        assert_eq!(reused.len(), 1);
        assert_eq!(reused[0].boot_id, "boot");
        assert_eq!(reused[0].node_id, "one");
        assert_eq!(json!(reused[0].rtt_ms), samples[0]["rtt_ms"]);
        assert!(reused[0].connect_ms >= 95);
        assert!(net.take_pairing_routes(&origin).is_none());
        server.abort();
    }

    fn seed_routes(net: &Network, origin: &str) {
        *net.pairing_routes.lock().unwrap() = Some(PairingRoutes {
            origin: origin.into(),
            measured: Instant::now(),
            samples: vec![Sample {
                target: None,
                node_id: "sampled".into(),
                boot_id: "boot".into(),
                connect_ms: 45,
                rtt_ms: Some(8),
            }],
        });
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_background_refresh_does_not_erase_valid_samples() {
        let net = Network::new(None, None, "", None).unwrap();
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", gate.local_addr().unwrap());
        seed_routes(&net, &origin);
        let maintain = net.maintain_pairing_routes(&origin);
        tokio::pin!(maintain);
        tokio::select! {
            biased;
            _=&mut maintain => panic!("refresh loop stopped"),
            _=tokio::time::sleep(Duration::from_secs(96))=>{}
        }
        tokio::select! {
            _=gate.accept()=>{},
            _=&mut maintain=>panic!("refresh loop stopped"),
            _=tokio::time::sleep(Duration::from_secs(8))=>panic!("no background refresh")
        }
        assert_eq!(
            net.take_pairing_routes(&origin).unwrap()[0].node_id,
            "sampled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pairing_routes_expire_and_never_cross_origins() {
        let net = Network::new(None, None, "", None).unwrap();
        let origin = "https://one.invalid";
        seed_routes(&net, origin);
        assert!(net.take_pairing_routes("https://two.invalid").is_none());
        assert!(net.take_pairing_routes(origin).is_none());
        seed_routes(&net, origin);
        tokio::time::advance(Duration::from_secs(120)).await;
        assert!(net.take_pairing_routes(origin).is_none());
    }

    fn assignment_request() -> AssignmentRequest<'static> {
        AssignmentRequest {
            device_id: "one",
            instance_id: "instance",
            attempt_id: "attempt",
            failed_assignment_id: None,
            previous_connection: None,
        }
    }

    #[tokio::test]
    async fn only_first_assignment_skips_probing_and_gate_still_chooses_node() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", gate.local_addr().unwrap());
        let probes = Arc::new(AtomicUsize::new(0));
        let count = probes.clone();
        let router = Router::new()
            .route("/agent/candidates", post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async { StatusCode::NOT_FOUND }
            }))
            .route("/agent/assign",post(|Json(body): Json<Value>|async move {
                if body["attempt_id"] == "attempt" {
                    assert_eq!(body["route_samples"][0]["node_id"], "sampled");
                } else {
                    assert!(body.get("route_samples").is_none());
                }
                Json(json!({"version":2,"node_id":"other","boot_id":"new","assignment_id":"fresh",
                    "agent_url":"ws://127.0.0.1/","expires_at":1.0,"access_ticket":"x".repeat(43)}))
            }));
        let server = tokio::spawn(async move { axum::serve(gate, router).await.unwrap() });
        let net = Network::new(None, None, "", None).unwrap();
        seed_routes(&net, &origin);
        for (attempt_id, expected) in [("attempt", 0), ("next", 1)] {
            let request = AssignmentRequest {
                attempt_id,
                ..assignment_request()
            };
            let result = net
                .assign_routed(&origin, "test", &request, true)
                .await
                .ok()
                .unwrap();
            assert_eq!(result.node_id, "other");
            assert_eq!(probes.load(Ordering::SeqCst), expected);
        }
        server.abort();
    }

    #[tokio::test]
    async fn stalled_candidate_and_connect_get_an_early_second_dial() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let net = Network::new(None, Some(proxy), "", None).unwrap();
        // Hold the candidate request and the first assignment dial before TLS.
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 256];
                socket.read_exact(&mut buf[..8]).await.unwrap();
                assert_eq!(&buf[..8], b"CONNECT ");
                held.push(socket);
            }
            held.last_mut()
                .unwrap()
                .write_all(b"HTTP/1.1 502 Failed\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let before = Instant::now();
        let result = timeout(
            Duration::from_secs(7),
            net.assign_routed("https://one.invalid", "test", &assignment_request(), true),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(before.elapsed() >= Duration::from_secs(3));
        timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn slow_assignment_response_is_not_reposted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", gate.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let router = Router::new().route(
            "/agent/assign",
            post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async {
                    tokio::time::sleep(Duration::from_millis(3200)).await;
                    StatusCode::FORBIDDEN
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(gate, router).await.unwrap() });
        let net = Network::new(None, None, "", None).unwrap();
        let req = assignment_request();
        let result = net
            .assign_body(&origin, "test", &req, json!(req), true)
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn mixed_gate_versions_retry_same_assignment_without_measurements() {
        use axum::{extract::State, routing::get};
        use std::sync::{Arc, Mutex};
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", gate.local_addr().unwrap());
        let agent_url = format!("ws://{}/", gate.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
        let router = Router::new()
            .route("/agent/candidates", post(move || async move {
                Json(json!({"version":1,"probe_version":1,"candidates":[{
                    "node_id":"one","boot_id":"boot","agent_url":agent_url
                }]}))
            }))
            .route("/readyz", get(|| async { StatusCode::OK }))
            .route("/agent/assign", post(|State(calls): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                let has_samples = body.get("route_samples").is_some();
                calls.lock().unwrap().push(body);
                if has_samples {
                    return (StatusCode::BAD_REQUEST, Json(Value::Null));
                }
                (StatusCode::OK, Json(json!({"version":2,"node_id":"one","boot_id":"boot",
                    "assignment_id":"first","agent_url":"ws://127.0.0.1/","expires_at":1.0,
                    "access_ticket":"x".repeat(43)})))
            }))
            .with_state(calls.clone());
        let server = tokio::spawn(async move { axum::serve(gate, router).await.unwrap() });
        let network = Network::new(None, None, "", None).unwrap();
        let request = AssignmentRequest {
            device_id: "one",
            instance_id: "instance",
            attempt_id: "attempt",
            failed_assignment_id: None,
            previous_connection: None,
        };
        let result = network
            .assign_routed(&origin, "test", &request, true)
            .await
            .ok()
            .unwrap();
        server.abort();
        assert_eq!(result.node_id, "one");
        let mut calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let samples = calls[0]
            .as_object_mut()
            .unwrap()
            .remove("route_samples")
            .unwrap();
        assert_eq!(samples[0]["node_id"], "one");
        assert_eq!(calls[0], calls[1]);
        assert_eq!(calls[1]["attempt_id"], "attempt");
    }

    #[tokio::test]
    async fn unavailable_candidate_discovery_does_not_block_default_assignment() {
        let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", gate.local_addr().unwrap());
        let router=Router::new()
            .route("/agent/candidates",post(||async{tokio::time::sleep(Duration::from_secs(20)).await;StatusCode::NOT_FOUND}))
            .route("/agent/assign",post(|Json(body):Json<Value>|async move{
                assert!(body.get("route_samples").is_none());
                Json(json!({"version":2,"node_id":"available","boot_id":"boot","assignment_id":"first",
                    "agent_url":"ws://127.0.0.1/","expires_at":1.0,"access_ticket":"x".repeat(43)}))
            }));
        let server = tokio::spawn(async move { axum::serve(gate, router).await.unwrap() });
        let network = Network::new(None, None, "", None).unwrap();
        let request = AssignmentRequest {
            device_id: "one",
            instance_id: "instance",
            attempt_id: "attempt",
            failed_assignment_id: None,
            previous_connection: None,
        };
        let result = timeout(
            Duration::from_secs(3),
            network.assign_routed(&origin, "test", &request, true),
        )
        .await
        .unwrap()
        .ok()
        .unwrap();
        assert_eq!(result.node_id, "available");
        server.abort();
    }
}
