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

#[derive(Serialize)]
pub(super) struct Sample {
    node_id: String,
    boot_id: String,
    connect_ms: u32,
}

impl Network {
    async fn measure(&self, discovery: &str, c: Candidate) -> Option<Sample> {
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
            node_id: c.node_id,
            boot_id: c.boot_id,
            connect_ms: start.elapsed().as_millis().clamp(1, 1500) as u32,
        })
    }

    pub(super) async fn routes(
        &self,
        origin: &str,
        token: &str,
        request: &AssignmentRequest<'_>,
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
            .header("accept", "application/vnd.rdh.core-probes+json")
            .bearer_auth(token)
            .json(&body);
        let reply = timeout(Duration::from_millis(900), async {
            let response = pending.send().await.ok()?.error_for_status().ok()?;
            Self::response_json(response).await.ok()
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| Error::message("Core candidates unavailable"))?;
        if reply["version"] != 1 || reply["probe_version"] != 1 {
            return Err(Error::message(
                "This Gate does not offer direct Core probes",
            ));
        }
        let candidates: Vec<Candidate> = serde_json::from_value(reply["candidates"].clone())
            .map_err(|_| Error::message("Invalid Core candidates"))?;
        if candidates.len() > 3 {
            return Err(Error::message("Too many Core candidates"));
        }
        let mut probes = stream::iter(candidates)
            .map(|c| self.measure(origin, c))
            .buffer_unordered(3);
        let mut samples = Vec::new();
        let _ = timeout(Duration::from_millis(1100), async {
            while let Some(sample) = probes.next().await {
                if let Some(sample) = sample {
                    samples.push(sample);
                }
            }
        })
        .await;
        Ok(samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::{Value, json};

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
