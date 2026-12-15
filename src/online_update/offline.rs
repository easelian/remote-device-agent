//! Linux CLI-only handover during a specific Core outage. Never downgrade
//! a web or connected update to local verification.
use super::{Error, Result, Worker, binding, json, put, read, report, slot, watch};
use crate::{config::DeviceConfig, rpc::Runtime};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn verify_outage(config: &Path, worker: &Worker, token: &str) -> Result<()> {
    if cfg!(target_os = "linux")
        && token.len() == 32
        && token.bytes().all(|b| b.is_ascii_hexdigit())
        && let Some((pid, status)) = binding::active(config)?
        && worker.owner.pid() == Some(pid)
        && status["state"] == "disconnected"
        && status["outage"] == token
        && read(&worker.dir.join("state"))? == Some(json!(format!("disconnected:{token}")))
    {
        return Ok(());
    }
    Err(Error::message("Core connection changed; retry the update"))
}

// Only called by the retry loop after the previous transport has been
// unbound and the writer stopped. No connection can start while frozen.
pub(crate) async fn freeze(token: &str, runtime: &Runtime, shutdown: &mut watch::Receiver<bool>) {
    let Ok(Some(dir)) = slot() else { return };
    let path = dir.join("command");
    let Ok(Some(command)) = read(&path) else {
        return;
    };
    let Some(id) = command
        .as_str()
        .and_then(|s| s.strip_prefix(&format!("freeze:{token}:")))
    else {
        return;
    };
    if !runtime.ready_for_update() {
        if read(&dir.join("refused")).ok().flatten().as_ref() != Some(&command) {
            let _ = put(&dir.join("refused"), &command);
        }
        return;
    }
    if read(&dir.join("refused")).ok().flatten().as_ref() == Some(&command) {
        return;
    }
    // A write error can follow a visible rename. Freeze until withdrawal.
    let _ = report(&format!("drained:{id}"));
    loop {
        if *shutdown.borrow() {
            return;
        }
        if let Ok(current) = read(&path)
            && current.as_ref() != Some(&command)
        {
            let _ = report(&format!("disconnected:{token}"));
            return;
        }
        tokio::select! {
            _=shutdown.changed()=>return,
            _=tokio::time::sleep(Duration::from_millis(25))=>{}
        }
    }
}

pub(super) async fn wait_paused(worker: &mut Worker, token: &str, id: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = read(&worker.dir.join("state"))?.unwrap_or_default();
        if state == "paused" {
            return Ok(());
        }
        if worker.owner.finished()?
            || Instant::now() >= deadline
            || (state != format!("disconnected:{token}") && state != format!("drained:{id}"))
            || read(&worker.dir.join("refused"))? == Some(json!(format!("freeze:{token}:{id}")))
        {
            return Err(Error::message(
                "Offline update cancelled: connection changed, busy or unacknowledged operations",
            ));
        }
        tokio::time::sleep(super::TICK).await;
    }
}

pub(crate) async fn before_connect(
    running: &binding::Running,
    config: &DeviceConfig,
    runtime: &Runtime,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    if !super::pending_commit() {
        return Ok(());
    }
    let dir = slot()?.ok_or_else(|| Error::message("Missing update slot"))?;
    let parent = read(&dir.join("parent"))?.ok_or_else(|| Error::message("Missing launcher"))?;
    let Some(id) = parent["offline_id"].as_str() else {
        return Ok(());
    };
    running.status(json!({"state":"local-ready","device_id":config.device_id,"version":env!("CARGO_PKG_VERSION"),
        "instance_id":runtime.receipts.instance_id,"transaction":id,"slot":dir.file_name().and_then(|s|s.to_str())}))?;
    super::await_publication(&mut shutdown, true).await?;
    // This durable acknowledgement survives a fast reconnect or another outage.
    if let Err(error) = put(&dir.join("installed-local"), &json!(id)) {
        eprintln!("Local installation acknowledgement failed: {error}");
    }
    Ok(())
}

pub(super) fn confirm(config: &Path, worker: &Worker, version: &str, id: &str) -> Result<()> {
    if let Some((pid, status)) = binding::active(config)?
        && Some(pid) == worker.owner.pid()
        && status["version"] == version
        && status["state"] == "local-ready"
        && status["device_id"] == DeviceConfig::read(config)?.device_id
        && status["instance_id"]
            .as_str()
            .is_some_and(crate::cluster::identifier)
        && status["transaction"] == id
        && status["slot"] == json!(worker.dir.file_name().and_then(|s| s.to_str()))
    {
        return Ok(());
    }
    Err(Error::message(
        "Offline candidate failed the local readiness check",
    ))
}

pub(super) async fn acknowledged(worker: &mut Worker, id: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until && matches!(worker.owner.finished(), Ok(false)) {
        if read(&worker.dir.join("installed-local")).ok().flatten() == Some(json!(id)) {
            return true;
        }
        tokio::time::sleep(super::TICK).await;
    }
    false
}

pub(super) async fn resumed(config: &Path, worker: &mut Worker) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until && !worker.owner.finished()? {
        if let Some((pid, s)) = binding::active(config)?
            && Some(pid) == worker.owner.pid()
            && matches!(
                s["state"].as_str(),
                Some("bound" | "active" | "disconnected")
            )
        {
            return Ok(());
        }
        tokio::time::sleep(super::TICK).await;
    }
    Err(Error::message("Previous Agent did not resume locally"))
}
