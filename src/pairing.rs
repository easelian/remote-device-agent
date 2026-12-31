use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

use crate::config::{DeviceConfig, same_hub, sha256_hex};
use crate::error::{Error, Result};
use crate::{network::Network, random, system};

fn next_pending_poll(sent: Instant, received: Instant, interval: Duration) -> Instant {
    // Gate tolerates 500 ms of arrival jitter. Even if this response was
    // delayed, the next request must stay outside its slow_down window.
    (sent + interval).max(received + interval.saturating_sub(Duration::from_millis(500)))
}

#[derive(Default)]
struct Backoff {
    seconds: u64,
}

impl Backoff {
    fn next_delay(&mut self) -> Duration {
        self.seconds = (self.seconds * 2).clamp(1, 30);
        Duration::from_secs(self.seconds)
    }
}

fn transient(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

// Report a failed poll immediately, then at most once per 30 seconds during an outage.
#[derive(Default)]
struct PollWarnings {
    last: Option<Instant>,
    backoff: Backoff,
}

impl PollWarnings {
    fn due(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(30))
        {
            return false;
        }
        self.last = Some(now);
        true
    }

    fn failed(&mut self, reason: impl std::fmt::Display) {
        if self.due(Instant::now()) {
            eprintln!("Could not check pairing status ({reason}). Retrying automatically.");
        }
    }

    fn retry_at(&mut self, interval: Duration) -> Instant {
        Instant::now() + self.backoff.next_delay().max(interval)
    }

    fn recovered(&mut self) {
        self.backoff = Backoff::default();
        if self.last.take().is_some() {
            eprintln!("Pairing status checks resumed.");
        }
    }
}

struct Pending {
    verification_url: String,
    user_code: String,
    device_code: String,
    expires: Duration,
    interval: Duration,
}

fn pending(value: &Value, origin: &str) -> Result<Pending> {
    let invalid_url = || Error::message("The Hub returned an invalid pairing URL");
    let uri = value
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .ok_or_else(invalid_url)?;
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or_else(invalid_url)?;
    let verification = Url::parse(uri).map_err(|_| invalid_url())?;
    let query: Vec<_> = verification.query_pairs().collect();
    if !same_hub(&verification.origin().ascii_serialization(), origin)
        || !verification.username().is_empty()
        || verification.password().is_some()
        || verification.fragment().is_some()
        || verification.path() != "/auth/pair"
        || query.len() != 1
        || query[0].0 != "code"
        || query[0].1 != user_code
    {
        return Err(invalid_url());
    }
    let invalid_response = || Error::message("The Hub returned an invalid pairing response");
    let device_code = value
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .ok_or_else(invalid_response)?;
    let expires = value
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(invalid_response)?;
    let interval = value
        .get("interval")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(invalid_response)?;
    Ok(Pending {
        verification_url: verification.to_string(),
        user_code: user_code.to_owned(),
        device_code: device_code.to_owned(),
        expires: Duration::from_secs_f64(expires.min(600.0)),
        interval: Duration::from_secs_f64(interval.clamp(3.0, 10.0)),
    })
}

async fn interrupted(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    server: String,
    token: String,
    roots: BTreeMap<String, String>,
    response: Value,
}

fn read_saved(path: &Path) -> Result<Option<Saved>> {
    crate::binding::read_optional(&crate::binding::sidecar(path, ".pairing.json"))?
        .map(|raw| serde_json::from_slice(&raw).map_err(Error::from))
        .transpose()
}

fn show(request: &Pending) {
    println!(
        "\nPairing code: {}\nOpen: {}\n",
        request.user_code, request.verification_url
    );
    println!(
        "Check the account, device and code in your browser, choose permissions, and approve binding."
    );
}

// The launcher has already checked the worker identity. A status file by
// itself is not authority to open an arbitrary URL on the desktop.
pub(crate) async fn resume_browser(path: &Path, status: &Value) -> Result<()> {
    if status["state"] != "waiting_for_binding" || crate::binding::pending_unbind(path)? {
        return Ok(());
    }
    if let Some(saved) = read_saved(path)? {
        let origin = crate::config::validate_gateway(&saved.server)?;
        let request = pending(&saved.response, &origin)?;
        if status["verification_url"] == request.verification_url
            && status["user_code"] == request.user_code
            && !path.exists()
        {
            show(&request);
            if let Some(open) = system::open_browser(&request.verification_url) {
                // A short-lived retry must give the desktop launcher time to
                // hand off the URL before its terminal session closes.
                let _ = tokio::time::timeout(Duration::from_secs(2), open).await;
            }
        }
    }
    Ok(())
}

pub(crate) fn pending_options(path: &Path) -> Result<Option<(String, BTreeMap<String, String>)>> {
    Ok(read_saved(path)?.map(|saved| (saved.server, saved.roots)))
}

enum PairingStep {
    Create,
    // Explicit unbind must return control to the caller if the Hub stays offline.
    Cleanup,
}

// Retry the same buffered request without changing the proposal identity.
async fn pairing_step(request: reqwest::RequestBuilder, step: PairingStep) -> Result<Value> {
    let expected = match step {
        PairingStep::Create => reqwest::StatusCode::CREATED,
        PairingStep::Cleanup => reqwest::StatusCode::OK,
    };
    let mut backoff = Backoff::default();
    loop {
        let attempt = request
            .try_clone()
            .ok_or_else(|| Error::message("Invalid pairing request"))?;
        let failure = match attempt.send().await {
            Ok(reply) if reply.status() == expected => match Network::response_json(reply).await {
                Err(Error::Io(error)) => Error::Io(error),
                result => return result,
            },
            Ok(reply) => {
                let status = reply.status().as_u16();
                let error = Error::message(format!("Pairing request failed (HTTP {status})"));
                if !transient(status) {
                    return Err(error);
                }
                error
            }
            Err(error) if error.is_builder() => {
                return Err(Error::message("Invalid pairing request"));
            }
            Err(error) => Error::message(format!("Hub request failed: {}", error.without_url())),
        };
        let delay = backoff.next_delay();
        if matches!(step, PairingStep::Cleanup) && delay.as_secs() > 8 {
            return Err(failure);
        }
        eprintln!(
            "Pairing interrupted ({failure}). Retrying in {}s.",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
    }
}

pub(crate) async fn cancel_saved(network: &Network, path: &Path) -> Result<()> {
    let Some(saved) = read_saved(path)? else {
        return Ok(());
    };
    crate::config::validate_gateway(&saved.server)?;
    let request = pending(&saved.response, &saved.server)?;
    let device_id = saved.response["device_id"]
        .as_str()
        .ok_or_else(|| Error::message("Pending pairing has no device identity"))?;
    let cancelled = pairing_step(
        network
            .json_post(
                &saved.server,
                "/api/pair/cancel",
                &json!({"device_code":request.device_code}),
            )?
            .bearer_auth(&saved.token),
        PairingStep::Cleanup,
    )
    .await?;
    if cancelled["state"] != "cancelled" {
        return Err(Error::message(
            "The Hub did not confirm pairing cancellation",
        ));
    }
    // Before approval there is no device route. Only a Hub that verified
    // the cancellation and closed this exact reservation can confirm that.
    if cancelled.get("unbound_device_id").and_then(Value::as_str) == Some(device_id) {
        return Ok(());
    }
    // An approved pairing can outlive its short-lived polling record. Its
    // reserved identity is persisted before the browser is opened.
    let result = pairing_step(
        network
            .json_post(
                &saved.server,
                "/api/agent/unbind",
                &json!({"device_id":device_id}),
            )?
            .bearer_auth(&saved.token),
        PairingStep::Cleanup,
    )
    .await?;
    if result["state"] != "unbound" || result["device_id"] != device_id {
        return Err(Error::message(
            "The Hub did not confirm pending device revocation",
        ));
    }
    Ok(())
}

fn confirms_unused(reply: &Value, device_id: &str) -> bool {
    reply["state"] == "expired_unused" && reply["device_id"] == device_id
}

// A poll may expire after an approval. Recovery must never unbind that
// device, even if an older Hub ignores the additional request header.
async fn confirm_unused(network: &Network, saved: &Saved, code: &str) -> Result<bool> {
    let device = saved.response["device_id"]
        .as_str()
        .filter(|id| valid_device_id(id))
        .ok_or_else(|| Error::message("Pending pairing has no valid device identity"))?;
    let attempt = network
        .json_post(
            &saved.server,
            "/api/pair/poll",
            &json!({"device_code":code}),
        )?
        .header("x-rdh-pair-resume", device)
        .bearer_auth(&saved.token)
        .timeout(Duration::from_secs(5));
    // Resume ordinary polling on *any* uncertain outcome. An approval
    // committed during the outage can only be retrieved by a normal poll.
    let Ok(reply) = attempt.send().await else {
        return Ok(false);
    };
    if reply.status() != reqwest::StatusCode::OK {
        return Ok(false);
    }
    Ok(Network::response_json(reply)
        .await
        .is_ok_and(|value| confirms_unused(&value, device)))
}

fn valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) async fn pair(
    network: &Network,
    server: &str,
    roots: &BTreeMap<String, String>,
    path: &Path,
    running: &crate::binding::Running,
    mut shutdown: watch::Receiver<bool>,
) -> Result<DeviceConfig> {
    let mut browser_opened = false;
    loop {
        if *shutdown.borrow() {
            return Err(Error::message("Operation canceled"));
        }
        let previous = read_saved(path)?;
        let mut confirm_saved = previous.is_some();
        let saved = if let Some(saved) = previous {
            if !same_hub(&saved.server, server) || &saved.roots != roots || saved.token.len() < 32 {
                return Err(Error::message(
                    "Pending pairing does not match this Hub or the selected local roots",
                ));
            }
            saved
        } else {
            println!(
                "Pairing lets the device owner manage automatic startup at user sign-in from the device page. It is off by default."
            );
            let token = random::url_token::<32>()?;
            let system = system::info();
            let proposal = json!({"name":system.hostname,"hostname":system.hostname,"os":system.os,
                "machine":system.machine,"roots":roots,"token_hash":sha256_hex(token.as_bytes())});
            let mut creation = network
                .json_post(server, "/api/pair/start", &proposal)?
                .header("Idempotency-Key", random::url_token::<32>()?);
            let measurements = tokio::select! {
                result=network.pairing_timings(server)=>result,
                _=interrupted(&mut shutdown)=>return Err(Error::message("Operation canceled")),
            };
            if let Some(samples) = measurements {
                creation = creation.header("x-rdh-pair-rtt", samples);
            }
            let response = tokio::select! {
                result = pairing_step(creation,PairingStep::Create) => result?,
                _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
            };
            pending(&response, server)?;
            if !response["device_id"].as_str().is_some_and(valid_device_id) {
                return Err(Error::message(
                    "The Hub did not reserve a valid device identity",
                ));
            }
            let saved = Saved {
                server: server.into(),
                token,
                roots: roots.clone(),
                response,
            };
            crate::storage::write_private_new(
                &crate::binding::sidecar(path, ".pairing.json"),
                &serde_json::to_vec(&saved)?,
            )?;
            saved
        };
        let request = pending(&saved.response, server)?;
        if *shutdown.borrow() || crate::binding::pending_unbind(path)? {
            return Err(Error::message("Operation canceled"));
        }
        let announce = |opened: &mut bool| -> Result<()> {
            running.status(json!({"state":"waiting_for_binding","version":env!("CARGO_PKG_VERSION"),"verification_url":request.verification_url,"user_code":request.user_code}))?;
            show(&request);
            if !*opened {
                drop(system::open_browser(&request.verification_url));
                *opened = true;
            }
            Ok(())
        };
        // A saved code may have expired or been approved while we were
        // stopped. Check it once before showing or opening its link.
        if !confirm_saved {
            announce(&mut browser_opened)?;
        }
        // Local time controls the displayed link only. The Hub decides whether
        // a proposal expired or was approved while this process was offline.
        let display_until = Instant::now() + request.expires;
        let mut visible = !confirm_saved;
        let hide_code = || {
            running.status(json!({
                "state":"checking_pairing", "version":env!("CARGO_PKG_VERSION")
            }))
        };
        let mut warnings = PollWarnings::default();
        let poll_body = json!({"device_code":request.device_code});
        // Register as soon as the code is shown. An older Hub ignores the
        // header and returns 202, preserving its ordinary polling interval.
        let mut next_poll = Instant::now();
        let mut wait_for_decision = !confirm_saved;
        let warmup = network.maintain_pairing_routes(server);
        tokio::pin!(warmup);
        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(display_until), if visible => {
                    hide_code()?;
                    visible = false;
                    continue;
                }
                _ = tokio::time::sleep_until(next_poll) => {},
                _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
            }
            let sent_at = Instant::now();
            let mut poll = network.json_post(server, "/api/pair/poll", &poll_body)?;
            if wait_for_decision {
                poll = poll
                    .header("x-rdh-pair-wait", "1")
                    .timeout(Duration::from_secs(7));
            } else {
                // A stalled ordinary poll must not consume the general 20s HTTP timeout.
                poll = poll.timeout(Duration::from_secs(4));
            }
            let send = async {
                let sending = poll.send();
                tokio::pin!(sending);
                tokio::select! {
                    biased;
                    reply = &mut sending => reply,
                    () = &mut warmup => sending.await,
                }
            };
            let response = tokio::select! {
                result = send => match result {
                    Ok(value) => value,
                    Err(error) => {
                        warnings.failed(error.without_url());
                        wait_for_decision = false;
                        next_poll = warnings.retry_at(request.interval);
                        continue;
                    }
                },
                _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
            };
            if crate::cli::verbose() {
                eprintln!(
                    "Pairing timing: poll_headers_ms={} status={}",
                    sent_at.elapsed().as_millis(),
                    response.status().as_u16()
                );
            }
            match response.status().as_u16() {
                200 => {
                    let body = tokio::select! {
                        _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
                        result = Network::response_json(response) => match result {
                            Ok(value) => value,
                            Err(Error::Io(error)) => {
                                warnings.failed(error);
                                next_poll = warnings.retry_at(request.interval);
                                wait_for_decision = false;
                                continue;
                            }
                            Err(error) => return Err(error),
                        },
                    };
                    warnings.recovered();
                    let mut config = body
                        .get("config")
                        .and_then(Value::as_object)
                        .cloned()
                        .ok_or_else(|| Error::message("Invalid device configuration"))?;
                    config.insert("token".into(), Value::String(saved.token.clone()));
                    #[cfg(windows)]
                    if config.get("shell").and_then(Value::as_str) == Some("/bin/sh") {
                        config.remove("shell");
                    }
                    if roots.contains_key("rdh_personal")
                        && config.remove("personal_confirmed") != Some(Value::Bool(true))
                    {
                        return Err(Error::message(
                            "This Hub does not support personal access. Use a project directory or update the Hub.",
                        ));
                    }
                    let model = DeviceConfig::parse(Value::Object(config))?;
                    if !same_hub(&model.gateway_url, server)
                        || &model.roots != roots
                        || model.device_id != saved.response["device_id"]
                    {
                        return Err(Error::message(
                            "The pairing response does not match the reserved device, Hub or file roots",
                        ));
                    }
                    return Ok(model);
                }
                202 => {
                    if confirm_saved && Instant::now() < display_until {
                        announce(&mut browser_opened)?;
                        visible = true;
                        confirm_saved = false;
                    }
                    warnings.recovered();
                    let waited = wait_for_decision
                        && response
                            .headers()
                            .get("x-rdh-pair-wait")
                            .is_some_and(|v| v == "1");
                    if waited {
                        // The wait already counts towards the polling interval.
                        next_poll = sent_at + request.interval;
                    } else {
                        // Re-arm the wait after a successful fallback poll.
                        // Legacy servers never advertise this capability.
                        wait_for_decision = response
                            .headers()
                            .get("x-rdh-pair-wait")
                            .is_some_and(|v| v == "supported");
                        next_poll = next_pending_poll(sent_at, Instant::now(), request.interval);
                    }
                    let drain_until = next_poll.max(Instant::now() + Duration::from_millis(250));
                    tokio::select! {
                        _ = tokio::time::timeout_at(drain_until,Network::response_json(response)) => {},
                        _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
                    }
                }
                status if transient(status) => {
                    wait_for_decision = false;
                    warnings.failed(format_args!("HTTP {status}"));
                    next_poll = warnings.retry_at(request.interval);
                }
                403 | 410 => {
                    drop(response);
                    if visible {
                        hide_code()?;
                        visible = false;
                        confirm_saved = true;
                    }
                    let unused = tokio::select! {
                        result = confirm_unused(network, &saved, &request.device_code) => result?,
                        _ = interrupted(&mut shutdown) => return Err(Error::message("Operation canceled")),
                    };
                    if unused {
                        break;
                    }
                    wait_for_decision = false;
                    warnings.failed("waiting for the Hub to confirm the saved pairing");
                    next_poll = warnings.retry_at(request.interval);
                }
                status => {
                    return Err(Error::message(format!(
                        "Pairing request failed (HTTP {status})"
                    )));
                }
            }
        }
        if *shutdown.borrow() || crate::binding::pending_unbind(path)? {
            return Err(Error::message("Operation canceled"));
        }
        crate::binding::remove_private(&crate::binding::sidecar(path, ".pairing.json"))?;
        println!(
            "The pairing request expired or was declined. Use the new link below, or run {} again to reopen it.",
            crate::COMMAND
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_saturate_and_reset_after_recovery() {
        let mut warnings = PollWarnings::default();
        for seconds in [1, 2, 4, 8, 16, 30, 30, 30] {
            assert_eq!(warnings.backoff.next_delay(), Duration::from_secs(seconds));
        }
        warnings.recovered();
        assert_eq!(warnings.backoff.next_delay(), Duration::from_secs(1));
        assert!(transient(524));
        assert!(!transient(410));
        assert!(!transient(400));
    }

    #[test]
    fn pending_poll_respects_interval_and_does_not_catch_up_in_a_burst() {
        let sent = Instant::now();
        for (interval, latency, expected) in
            [(3000, 400, 3000), (6000, 400, 6000), (3000, 4700, 7200)]
        {
            let ms = Duration::from_millis;
            assert_eq!(
                next_pending_poll(sent, sent + ms(latency), ms(interval)),
                sent + ms(expected)
            );
        }
    }

    #[tokio::test]
    async fn creation_reuses_key_and_body_after_an_interrupted_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for length in [128, 2] {
                let (mut stream, _) = socket.accept().await.unwrap();
                let mut data = vec![];
                while !data.ends_with(b"\r\n\r\n{}") {
                    assert!(stream.read_buf(&mut data).await.unwrap() > 0 && data.len() < 4096);
                }
                assert!(
                    String::from_utf8(data)
                        .unwrap()
                        .to_lowercase()
                        .contains("idempotency-key: same-key")
                );
                let reply = format!(
                    "HTTP/1.1 201 Created\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{{}}"
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let network = Network::new(None, None, "", None).unwrap();
        let request = network
            .json_post(&origin, "/api/pair/start", &json!({}))
            .unwrap()
            .header("Idempotency-Key", "same-key");
        assert_eq!(
            pairing_step(request, PairingStep::Create).await.unwrap(),
            json!({})
        );
        server.await.unwrap();
    }

    #[test]
    fn poll_warnings_are_limited_until_the_next_outage() {
        let start = Instant::now();
        let mut warnings = PollWarnings::default();
        assert!(warnings.due(start));
        assert!(!warnings.due(start + Duration::from_secs(29)));
        assert!(warnings.due(start + Duration::from_secs(30)));
        warnings.recovered();
        assert!(warnings.due(start + Duration::from_secs(31)));
    }

    #[tokio::test]
    async fn only_interrupted_transport_is_retryable_after_poll_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (length, interrupted) in [(128, true), (1, false)] {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", socket.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = socket.accept().await.unwrap();
                let mut buf = [0; 4096];
                assert!(stream.read(&mut buf).await.unwrap() > 0);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{{"
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            });
            let reply = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(url)
                .send()
                .await
                .unwrap();
            let error = Network::response_json(reply).await.unwrap_err();
            if interrupted {
                assert!(matches!(error, Error::Io(_)));
            } else {
                assert!(matches!(error, Error::Json(_)));
            }
            server.await.unwrap();
        }
    }

    #[test]
    fn recovery_requires_an_exact_unused_reply() {
        let proof = json!({"state":"expired_unused","device_id":"local"});
        assert!(confirms_unused(&proof, "local"));
        assert!(!confirms_unused(&proof, "other"));
        for reply in [
            json!({"error":"expired_token"}),
            json!({"state":"expired_unused"}),
            json!({"state":"bound","device_id":"local"}),
            json!({"state":"cancelled","unbound_device_id":"local"}),
        ] {
            assert!(!confirms_unused(&reply, "local"));
        }
    }

    fn response(uri: &str) -> Value {
        json!({"verification_uri_complete":uri,"user_code":"ABCD","device_code":"id", "interval":3, "expires_in":600})
    }

    #[test]
    fn pairing_link_is_bound_to_the_selected_origin_and_code() {
        let uri = "https://example.com/auth/pair?code=ABCD";
        let accepted = pending(&response(uri), "https://example.com").unwrap();
        assert_eq!(accepted.verification_url, uri);
        for uri in [
            "https://evil.example/auth/pair?code=ABCD",
            "https://example.com/auth/pair?code=OTHER",
            "https://example.com/auth/pair?code=ABCD&x=1",
            "https://example.com/auth/pair?code=ABCD&code=ABCD",
            "https://example.com/auth/pair?code=ABCD#section",
            "https://user@example.com/auth/pair?code=ABCD",
            "https://user:secret@example.com/auth/pair?code=ABCD",
            "https://example.com/auth/pair/?code=ABCD",
            "https://example.com/admin/pair?code=ABCD",
            "https://example.com/auth/login?code=ABCD",
            "https://example.com/other/pair?code=ABCD",
        ] {
            assert!(
                pending(&response(uri), "https://example.com").is_err(),
                "{uri}"
            );
        }
    }
}
