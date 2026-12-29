//! Agent connection lifecycle, request admission and control recovery.
mod link;
mod return_path;
use return_path::Return;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{sync::watch, time::Instant};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

use crate::config::DeviceConfig;
use crate::error::{Error, Result};
use crate::network::{AssignmentError, Network, WebSocket, WebSocketError};
use crate::rpc::Runtime;
use crate::{random, transport};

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

enum End {
    Stop,
    Rediscover,
    Retry { was_ready: bool, reason: String },
    Fatal(String),
    Authorization(String),
}

const RECOVERY_BUDGET: Duration = Duration::from_secs(12);
const FAST_ACTIVATION_BUDGET: Duration = Duration::from_secs(3);

fn bounded_activation_deadline(
    original: Instant,
    absolute: Instant,
    now: Instant,
) -> Option<Instant> {
    (absolute > now).then(|| original.max(absolute.min(now + FAST_ACTIVATION_BUDGET)))
}

const FIRST_RETRY_MS: u64 = 1_000;

struct RetryDelays {
    discovery_ms: u64,
    core_ms: u64,
}

impl RetryDelays {
    fn new() -> Self {
        Self {
            discovery_ms: FIRST_RETRY_MS,
            core_ms: FIRST_RETRY_MS,
        }
    }

    fn next(&mut self, core_attempted: bool, was_ready: bool, immediate: bool) -> u64 {
        if was_ready {
            *self = Self::new();
        }
        // Reaching a Core proves discovery answered. The Core still has its
        // own backoff if it repeatedly fails to activate this Agent.
        let delay = if core_attempted {
            self.discovery_ms = FIRST_RETRY_MS;
            &mut self.core_ms
        } else {
            &mut self.discovery_ms
        };
        if immediate {
            return 0;
        }
        let wait = *delay;
        *delay = (wait * 2).min(30_000);
        wait
    }
}

struct SessionState {
    trace: Option<crate::trace::Trace>,
    running: Option<Arc<crate::binding::Running>>,
    failed_assignment: Option<String>,
    discovery_attempt: Option<String>,
    pairing_discovery: u8,
    previous_connection: Option<crate::cluster::Identity>,
    recovery_started: Option<Instant>,
    process_started: Instant,
    core_attempted: bool,
    fast_core_attempts: u8,
    retried_activation: bool,
    reconnects: u64,
    handoffs: u64,
    outage: Option<String>,
    last_interruption: Option<String>,
    last_recovery_ms: Option<u64>,
    notice: Option<tokio::sync::oneshot::Sender<Duration>>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            running: None,
            trace: None,
            failed_assignment: None,
            discovery_attempt: None,
            pairing_discovery: 0,
            previous_connection: None,
            recovery_started: None,
            process_started: Instant::now(),
            core_attempted: false,
            fast_core_attempts: 0,
            retried_activation: false,
            reconnects: 0,
            handoffs: 0,
            outage: None,
            last_interruption: None,
            last_recovery_ms: None,
            notice: None,
        }
    }

    fn start_notice(&mut self) {
        if crate::cli::verbose() || self.notice.is_some() {
            return;
        }
        let (send, mut receive) = tokio::sync::oneshot::channel::<Duration>();
        self.notice = Some(send);
        let recovering = self.recovery_started.is_some();
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(5), &mut receive)
                .await
                .is_ok()
            {
                return;
            }
            if recovering {
                eprintln!("Connection interrupted. Reconnecting automatically...");
            } else {
                eprintln!("Still connecting to the Hub...");
            }
            if let Ok(elapsed) = receive.await
                && recovering
            {
                println!("Connection restored after {:.1}s", elapsed.as_secs_f64());
            }
        });
    }

    // Only the first allocation after a successful pairing uses this budget.
    // A lost reply re-enters the normal serial retry path with the same attempt
    // ID. Never race two allocation requests or alter reconnect deadlines.
    fn discovery_deadline(&mut self, now: Instant) -> Instant {
        if let Some(deadline) = self.fast_deadline() {
            return deadline.min(now + Duration::from_secs(3));
        }
        let seconds = match self.pairing_discovery {
            2 => 5,
            1 => 7,
            _ => 20,
        };
        self.pairing_discovery = self.pairing_discovery.saturating_sub(1);
        now + Duration::from_secs(seconds)
    }

    fn fast_deadline(&self) -> Option<Instant> {
        self.recovery_started
            .map(|started| started + RECOVERY_BUDGET)
            .filter(|deadline| *deadline > Instant::now())
    }

    fn local_status(&self, config: &DeviceConfig, phase: &str) -> Value {
        json!({"state":phase,"device_id":config.device_id,"version":env!("CARGO_PKG_VERSION"),
            "reconnects":self.reconnects,"handoffs":self.handoffs,"last_interruption":self.last_interruption,
            "last_recovery_ms":self.last_recovery_ms})
    }

    fn report(&self, event: &str, extra: Value) {
        if !crate::cli::verbose() {
            return;
        }
        eprintln!(
            "Connection lifecycle: {}",
            json!({
                "event":event,"monotonic_ms":self.process_started.elapsed().as_millis(),
                "connection":self.previous_connection,"detail":extra,
            })
        );
    }
}

fn publish_ready(state: &SessionState, config: &DeviceConfig, runtime: &Runtime, clustered: bool) {
    let mut value = state.local_status(config, "active");
    value["instance_id"] = json!(runtime.receipts.instance_id);
    value["connection"] = json!(runtime.last_cluster_identity());
    if let Some(running) = &state.running
        && let Err(error) = running.status(value)
    {
        eprintln!("Could not publish local Agent readiness: {error}");
    }
    if clustered && !crate::online_update::pending_commit() {
        let _ = crate::online_update::report("active");
    }
}

type Transport = (
    futures_util::stream::SplitStream<WebSocket>,
    transport::Sender,
    watch::Receiver<bool>,
    tokio::task::JoinHandle<std::result::Result<(), ()>>,
);

fn start_transport(socket: WebSocket, trace: Option<crate::trace::Trace>) -> Transport {
    let (mut sink, stream) = socket.split();
    let (sender, mut rx, send_failed) = transport::channel();
    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            let pending = if let Some(trace) = trace.as_ref().filter(|_| frame.rpc) {
                trace.reserve("out", "text", frame.message.clone().into_data())
            } else {
                None
            };
            if tokio::time::timeout(Duration::from_secs(5), frame.write_to(&mut sink))
                .await
                .map_err(|_| ())?
                .is_err()
            {
                return Err(());
            }
            if let Some(pending) = pending {
                pending.commit();
            }
        }
        Ok::<(), ()>(())
    });
    (stream, sender, send_failed, writer)
}

type Candidate = (WebSocket, crate::cluster::Identity);

async fn candidate(
    network: &Network,
    config: &DeviceConfig,
    source: crate::cluster::Identity,
    offer: Value,
    info: Value,
    feedback: &mut Option<String>,
) -> Option<Candidate> {
    let discovery = config.discovery_url.as_deref()?;
    let attempt = random::hex_token::<16>().ok()?;
    // Never send previous_connection here: it authorizes Gate to retire a detached socket.
    let previous_failure = feedback.take();
    let request = crate::cluster::AssignmentRequest {
        device_id: &config.device_id,
        instance_id: &source.instance_id,
        attempt_id: &attempt,
        failed_assignment_id: previous_failure.as_deref(),
        previous_connection: None,
    };
    let assignment = if let Some(target) = offer.get("return_to") {
        let id = target["node_id"].as_str()?;
        let selected = network
            .return_assignment(discovery, &config.token, &request, id)
            .await
            .ok()?;
        if selected.node_id != id || selected.boot_id != target["boot_id"].as_str()? {
            return None;
        }
        selected
    } else {
        network
            .assign_routed(
                discovery,
                &config.token,
                &request,
                previous_failure.is_none(),
            )
            .await
            .ok()?
    };
    if assignment.node_id == source.node_id {
        return None;
    }
    // Avoid getting stuck on an unreachable target. A busy or cancelled
    // transfer after handoff_ready is not an endpoint failure.
    *feedback = Some(assignment.assignment_id.clone());
    let target = assignment.target(discovery).ok()?;
    let mut socket = network
        .websocket_at(
            &target,
            assignment.connect_ip,
            &config.device_id,
            &assignment.access_ticket,
        )
        .await
        .ok()?;
    let hello = json!({"type":"handoff_hello","version":1,"offer":offer,"info":info,
        "cluster":{"version":1,"assignment_id":assignment.assignment_id,"node_id":assignment.node_id,"boot_id":assignment.boot_id}});
    socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .ok()?;
    let Message::Text(frame) = socket.next().await?.ok()? else {
        return None;
    };
    let ready: Value = serde_json::from_str(&frame).ok()?;
    let next: crate::cluster::Identity = serde_json::from_value(ready["cluster"].clone()).ok()?;
    if ready["type"] != "handoff_ready"
        || !assignment.matches(&next, &config.device_id, &source.instance_id)
        || next.generation != source.generation.checked_add(1)?
    {
        return None;
    }
    *feedback = None;
    let ack = json!({"type":"handoff_ack","cluster":next});
    socket
        .send(Message::Text(ack.to_string().into()))
        .await
        .ok()?;
    let Message::Text(frame) = socket.next().await?.ok()? else {
        return None;
    };
    let active: Value = serde_json::from_str(&frame).ok()?;
    (active == json!({"type":"active","cluster":next})).then_some((socket, next))
}

async fn session(
    network: &Network,
    config: &DeviceConfig,
    runtime: &Arc<Runtime>,
    shutdown: &mut watch::Receiver<bool>,
    state: &mut SessionState,
) -> End {
    state.core_attempted = false;
    let cold_start = state.previous_connection.is_none()
        && state.discovery_attempt.is_none()
        && state.recovery_started.is_none()
        && state.failed_assignment.is_none();
    let attempt_start = Instant::now();
    let (assignment, prepared) = if let Some(discovery) = &config.discovery_url {
        if state.discovery_attempt.is_none() {
            match random::hex_token::<16>() {
                Ok(id) => state.discovery_attempt = Some(id),
                Err(_) => return End::Fatal("Unable to create discovery attempt".into()),
            }
        }
        let deadline = state.discovery_deadline(Instant::now());
        let request = crate::cluster::AssignmentRequest {
            device_id: &config.device_id,
            instance_id: &runtime.receipts.instance_id,
            attempt_id: state.discovery_attempt.as_deref().unwrap(),
            failed_assignment_id: state.failed_assignment.as_deref(),
            previous_connection: state.previous_connection.as_ref(),
        };
        let assigned = tokio::select! {
            value=tokio::time::timeout_at(deadline, network.assign_session(discovery,&config.token,&request,cold_start))=>value.unwrap_or(Err(AssignmentError::Unavailable("Cluster discovery timed out"))),
            _=interrupted(shutdown)=>return End::Stop,
        };
        match assigned {
            Ok((assignment, prepared)) => {
                state.pairing_discovery = 0;
                state.discovery_attempt = None;
                state.failed_assignment = Some(assignment.assignment_id.clone());
                (Some(assignment), prepared)
            }
            Err(AssignmentError::Unauthorized(status)) => {
                return End::Authorization(format!(
                    "Cluster discovery authorization rejected (HTTP {status})"
                ));
            }
            Err(AssignmentError::StaleReconnect) => {
                state.report("stale_reconnect", json!({}));
                // Gate rejected the release proof. Start a fresh assignment;
                // the Runtime fence and receipts still belong to this process.
                state.previous_connection = None;
                state.failed_assignment = None;
                state.discovery_attempt = None;
                return End::Rediscover;
            }
            Err(AssignmentError::Unavailable(reason)) => {
                return End::Retry {
                    was_ready: false,
                    reason: reason.into(),
                };
            }
        }
    } else {
        (None, None)
    };
    let target = if let Some(assignment) = &assignment {
        match assignment.target(config.discovery_url.as_deref().unwrap()) {
            Ok(target) => target,
            Err(_) => return End::Fatal("Cluster returned an invalid connection target".into()),
        }
    } else {
        config.gateway_url.clone()
    };
    let credential = assignment
        .as_ref()
        .map_or(config.token.as_str(), |assignment| {
            assignment.access_ticket.as_str()
        });
    state.core_attempted = true;
    let assigned_at = Instant::now();
    let recovery_deadline = state.fast_deadline();
    let connect_deadline = recovery_deadline.map(|deadline| {
        state.fast_core_attempts = state.fast_core_attempts.saturating_add(1);
        deadline.min(Instant::now() + Duration::from_secs(3))
    });
    let connect = async {
        let connect = network.websocket_prepared(
            &target,
            assignment.as_ref().and_then(|a| a.connect_ip),
            &config.device_id,
            credential,
            prepared,
        );
        match connect_deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, connect)
                .await
                .unwrap_or_else(|_| {
                    Err(WebSocketError::Network("Core connection timed out".into()))
                }),
            None => connect.await,
        }
    };
    let socket = tokio::select! {
        value = connect => match value {
            Ok(socket) => socket,
            Err(WebSocketError::Unauthorized(status)) if assignment.is_some() => {
                // This handshake used a short-lived ticket. Only discovery
                // authenticates the persistent device credential.
                return End::Retry { was_ready: false, reason: format!("Core ticket rejected (HTTP {status})") };
            }
            Err(WebSocketError::Unauthorized(status)) => return End::Authorization(format!("Gateway authorization rejected (HTTP {status})")),
            Err(WebSocketError::Network(reason)) => return End::Retry { was_ready: false, reason },
        },
        _ = interrupted(shutdown) => return End::Stop,
    };
    let websocket_at = Instant::now();
    let mut ready_at = websocket_at;
    let (mut stream, mut sender, mut send_failed, mut writer) =
        start_transport(socket, state.trace.clone());
    let mut generation = runtime.next_generation();
    let active_ids = Arc::new(Mutex::new(HashSet::new()));
    type Attempt<'a> = futures_util::future::BoxFuture<'a, (Option<Candidate>, Option<String>)>;
    let mut pending: Option<Attempt<'_>> = None;
    let mut assessment: Option<futures_util::future::BoxFuture<'_, Option<(Return, Value)>>> = None;
    let mut next_watch: Option<Return> = None;
    let mut returning: Option<Return> = None;
    let mut failed_target = None;
    let mut retry_at = Instant::now();
    let mut source_closed = false;
    let mut permissions = runtime.access_changed.subscribe();
    let mut refresh_permissions = None;
    let mut capabilities = runtime.mcp_changes();
    let information = runtime.info();
    if serde_json::to_vec(&information).map_or(true, |bytes| bytes.len() > 16 * 1024) {
        writer.abort();
        return End::Fatal("Device information exceeds the Hub hello limit".into());
    }
    let mut hello = json!({"type":"hello", "version":1, "info":information});
    if let Some(assignment) = &assignment {
        hello["cluster"] = json!({"version":1,"assignment_id":assignment.assignment_id,"node_id":assignment.node_id,"boot_id":assignment.boot_id});
    }
    if sender.json(&hello).is_err() {
        writer.abort();
        return End::Retry {
            was_ready: false,
            reason: "Gateway send failed".into(),
        };
    }
    let core_deadline = recovery_deadline.map(|d| d.min(Instant::now() + Duration::from_secs(3)));
    let ready_deadline = tokio::time::sleep_until(
        core_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(10)),
    );
    tokio::pin!(ready_deadline);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_pong = tokio::time::interval(Duration::from_secs(4));
    idle_pong.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_pongs_enabled = false;
    // A negotiated heartbeat reply usually confirms the peer before a transport probe is needed.
    let fallback_ping = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(fallback_ping);
    let mut fallback_armed = false;
    let mut ready = false;
    let mut accepted: Option<crate::cluster::Identity> = None;
    let mut transport_interrupted = false;
    let mut link = link::Link::new();
    let mut check = tokio::time::interval(Duration::from_secs(2));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut awaiting: Option<Instant> = None;
    let mut writer_finished = false;
    let mut pending_receipts = std::collections::VecDeque::<String>::new();
    let mut updates = crate::online_update::Changes::session();
    let outcome = loop {
        tokio::select! {
            _ = interrupted(shutdown) => break End::Stop,
            // Publish the new hello after the management reply and concurrent calls drain.
            _ = permissions.changed() => {
                refresh_permissions = Some(Instant::now() + Duration::from_millis(350));
            },
            _ = tokio::time::sleep_until(refresh_permissions.unwrap_or_else(Instant::now)),
                if refresh_permissions.is_some() && pending.is_none() => {
                if active_ids.lock().is_ok_and(|tasks| tasks.is_empty()) {
                    break End::Rediscover
                }
                refresh_permissions = Some(Instant::now() + Duration::from_millis(350));
            },
            _ = capabilities.changed() => break End::Rediscover,
            change=async{assessment.as_mut().unwrap().await}, if assessment.is_some() && pending.is_none() && ready && !source_closed => {
                assessment=None;
                if let Some((watch,offer))=change && let Some(source)=accepted.clone() {
                    if !pending_receipts.is_empty() || !active_ids.lock().is_ok_and(|tasks|tasks.is_empty()){
                        assessment=Some(Box::pin(watch.watch(network,config,source,true)));
                        continue;
                    }
                    returning=Some(watch);
                    let info=runtime.info();
                    pending=Some(Box::pin(async move{
                        let mut feedback=None;
                        let attempt=candidate(network,config,source,offer,info,&mut feedback);
                        let result=tokio::time::timeout(RECOVERY_BUDGET,attempt).await.ok().flatten();
                        (result,None)
                    }));
                    state.report("return_started",json!({}));
                }
            }
            result=async{pending.as_mut().unwrap().await}, if pending.is_some()=>{
                pending=None;
                let (result,feedback)=result;
                failed_target=feedback;
                let was_return=returning.take();
                let Some((socket,id))=result else{
                    next_watch=None;
                    if let Some(watch)=was_return && let Some(current)=accepted.clone() {
                        assessment=Some(Box::pin(watch.watch(network,config,current,true)));
                    }
                    state.report("handoff_failed",json!({"source_closed":source_closed}));
                    if source_closed {break End::Retry{was_ready:true,reason:"Gateway disconnected".into()};}
                    retry_at=Instant::now()+Duration::from_secs(2);
                    continue;
                };
                let (new_stream,new_sender,new_failure,new_writer)=start_transport(socket,state.trace.clone());
                let next=runtime.next_generation();
                if !runtime.switch_cluster(generation,next,id.clone(),new_sender.clone()){
                    new_writer.abort();
                    break End::Retry{was_ready:true,reason:"Cluster rejected handoff".into()};
                }
                writer.abort();
                (stream,sender,send_failed,writer)=(new_stream,new_sender,new_failure,new_writer);
                generation=next;
                if let Some(watch)=next_watch.take(){
                    assessment=Some(Box::pin(watch.watch(network,config,id.clone(),false)));
                }
                if was_return.is_some(){state.report("return_complete",json!({}));}
                accepted=Some(id.clone());
                state.previous_connection=Some(id);
                pending_receipts=runtime.receipts.pending().into();
                source_closed=false;
                awaiting=None;
                idle_pongs_enabled=false;
                fallback_armed=false;
                heartbeat.reset();
                state.handoffs+=1;
                publish_ready(state,config,runtime,true);
                state.report("handoff_complete",json!({}));
            }
            _=updates.changed(),if ready && pending.is_none() && crate::online_update::managed()=>{
                if crate::online_update::pause_requested().unwrap_or(false) {
                    if !runtime.ready_for_update() {
                        updates.retry();
                        continue;
                    }
                    // A failed directory sync can still leave a visible marker.
                    let _ = crate::online_update::report("drained");
                    // Serialize freezing admission with the WebSocket reader.
                    loop {
                        if *shutdown.borrow(){break;}
                        if matches!(crate::online_update::pause_requested(), Ok(false)) {
                            // Pause was withdrawn before the worker shut down.
                            let _ = crate::online_update::report("active");
                            break;
                        }
                        tokio::select! {
                            _ = interrupted(shutdown) => break,
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                    }
                    if *shutdown.borrow(){break End::Stop;}
                }
            }
            _ = &mut ready_deadline, if !ready => {
                transport_interrupted = true;
                break End::Retry {
                    was_ready: false,
                    reason: if accepted.is_some() { "Core activation timed out" } else { "Gateway ready timed out" }.into(),
                };
            },
            _ = &mut writer => {
                writer_finished = true;
                transport_interrupted = true;
                break End::Retry { was_ready: ready, reason: "Gateway send failed".into() };
            },
            _ = send_failed.changed() => break End::Retry { was_ready: ready, reason: "Gateway send budget exceeded".into() },
            replay = async {
                runtime.resend_receipt(&sender, pending_receipts.front().expect("pending receipt")).await
            }, if !pending_receipts.is_empty() && !source_closed => {
                if replay.is_err() {
                    break End::Retry { was_ready: ready, reason: "Gateway receipt replay failed".into() };
                }
                pending_receipts.pop_front();
            },
            _ = idle_pong.tick(), if idle_pongs_enabled && !source_closed => sender.send_idle_pong(),
            _ = &mut fallback_ping, if fallback_armed && !source_closed => {
                fallback_armed = false;
                if sender.send(Message::Ping(Default::default())).is_err() {
                    break End::Retry { was_ready: true, reason: "Gateway send budget exceeded".into() };
                }
            }
            _ = check.tick(), if ready && !source_closed => {
                if link.changed(){
                    state.report("link_check",json!({}));
                    if sender.send(Message::Ping(Default::default())).is_err(){
                        break End::Retry{was_ready:true,reason:"Gateway send budget exceeded".into()};
                    }
                    // Repeated interface notifications must not postpone a dead link forever.
                    awaiting.get_or_insert_with(Instant::now);
                    fallback_armed=true;
                    fallback_ping.as_mut().reset(Instant::now()+Duration::from_secs(2));
                }
                if awaiting.is_some_and(|t|t.elapsed()>=Duration::from_secs(10)){
                    break End::Retry{was_ready:true,reason:"Gateway heartbeat timed out".into()};
                }
            }
            _ = heartbeat.tick(), if ready && !source_closed => {
                awaiting.get_or_insert_with(Instant::now);
                if idle_pongs_enabled {
                    idle_pong.reset();
                    fallback_ping.as_mut().reset(Instant::now() + Duration::from_secs(4));
                    fallback_armed = true;
                }
                if sender.heartbeat(accepted.is_some(), !idle_pongs_enabled).is_err() {
                    break End::Retry { was_ready: true, reason: "Gateway send budget exceeded".into() };
                }
            }
            message = stream.next(), if !source_closed => {
                // The old Core can observe the commit before the new active frame arrives.
                if pending.is_some() && matches!(&message,None|Some(Err(_))|Some(Ok(Message::Close(None)))
                    |Some(Ok(Message::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame{code:CloseCode::Away,..}))))){
                    source_closed=true;
                    continue;
                }
                let (raw,frame_kind) = match message {
                    Some(Ok(Message::Text(value))) => (value.into(), "text"),
                    Some(Ok(Message::Binary(value))) => (value, "binary"),
                    // Tungstenite queues the matching Pong on read and flushes it
                    // on the next socket poll, even when the application is idle.
                    Some(Ok(Message::Ping(_))) => {
                        if idle_pongs_enabled { idle_pong.reset(); }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting = None;
                        fallback_armed = false;
                        continue;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if !ready && assignment.is_some() && frame.as_ref().is_some_and(|frame| {
                            frame.code == CloseCode::Policy
                                && matches!(frame.reason.as_ref(), "Cluster handshake required" | "unauthorized")
                        }) {
                            // Older Cores used 1008 when the assigned boot had
                            // changed. Request a new ticket with the same Agent instance.
                            state.failed_assignment = None;
                            break End::Retry { was_ready: false, reason: "Core rejected the cluster assignment".into() };
                        }
                        if frame.as_ref().is_some_and(|frame| frame.code == CloseCode::Policy) {
                            break End::Authorization("Gateway authorization was revoked or the connection was rejected".into());
                        }
                        if !ready && frame.as_ref().is_some_and(|frame| {
                            frame.code == CloseCode::Again
                                && matches!(frame.reason.as_ref(), "device_already_connected" | "cluster_connection_stale" | "assignment_expired")
                        }) {
                            // A valid Core waiting for ownership is not an
                            // unreachable target; do not put it into cooldown.
                            state.failed_assignment = None;
                        }
                        transport_interrupted = frame.as_ref().is_none_or(|frame| {
                            matches!(frame.code, CloseCode::Normal | CloseCode::Away | CloseCode::Status | CloseCode::Abnormal)
                        });
                        let reason=frame.map_or_else(||"WebSocket closed without a code".to_string(),|f|format!("WebSocket closed (code {})",u16::from(f.code)));
                        break End::Retry {was_ready:ready,reason};
                    }
                    Some(Ok(_)) => continue,
                    other => {
                        transport_interrupted = true;
                        let reason=match other{
                            Some(Err(tokio_tungstenite::tungstenite::Error::Io(e)))=>format!("Socket error ({:?})",e.kind()),
                            Some(Err(tokio_tungstenite::tungstenite::Error::Protocol(_)))=>"WebSocket protocol interrupted".into(),
                            Some(Err(_))=>"WebSocket read failed".into(),
                            _=>"WebSocket stream ended".into()
                        };
                        break End::Retry { was_ready: ready, reason };
                    }
                };
                let value = match serde_json::from_slice::<Value>(&raw) {
                    Ok(Value::Object(value)) => Value::Object(value),
                    _ => break End::Retry { was_ready: ready, reason: "Invalid Gateway message".into() },
                };
                if ready && let Some(trace)=&state.trace
                    && matches!(value["type"].as_str(),Some("request"|"operation_ack"))
                    && let Some(pending)=trace.reserve("in",frame_kind,raw) {
                    pending.commit();
                }
                if !ready {
                    if let Some(assignment)=&assignment {
                        let expected_type = if accepted.is_some() { "active" } else { "ready" };
                        if value["type"] != expected_type {
                            break End::Retry{was_ready:false,reason:format!("Core did not send the expected {expected_type} message")};
                        }
                        let identity=value.get("cluster").cloned().and_then(|v|serde_json::from_value::<crate::cluster::Identity>(v).ok());
                        let Some(identity)=identity.filter(|id|assignment.matches(id,&config.device_id,&runtime.receipts.instance_id)) else {
                            break End::Retry{was_ready:false,reason:"Invalid cluster connection identity".into()};
                        };
                        if let Some(current)=&accepted {
                            if current!=&identity || !runtime.activate_cluster(generation) {
                                break End::Retry{was_ready:false,reason:"Cluster did not confirm activation".into()};
                            }
                        } else {
                            if !runtime.bind_cluster(generation,identity.clone(),sender.clone()) {
                                break End::Retry{was_ready:false,reason:"Cluster control generation was rejected".into()};
                            }
                            // Each stage has its own allowance within the same recovery budget.
                            if let (Some(original), Some(absolute)) = (core_deadline, state.fast_deadline())
                                && let Some(deadline) = bounded_activation_deadline(original, absolute, Instant::now())
                            {
                                ready_deadline.as_mut().reset(deadline);
                            }
                            ready_at = Instant::now();
                            accepted=Some(identity);
                            continue;
                        }
                    } else {
                    if value.get("type").and_then(Value::as_str) != Some("ready") {
                        break End::Retry { was_ready: false, reason: "Gateway did not send ready".into() };
                    }
                    if !runtime.bind(generation, sender.clone()) {
                        break End::Fatal("Agent could not bind the ready connection".into());
                    }
                    }
                    if let Some(start)=state.recovery_started {
                        state.reconnects+=1;
                        state.last_recovery_ms=Some(start.elapsed().as_millis() as u64);
                    }
                    let active_at = Instant::now();
                    if accepted.is_none() {
                        ready_at = active_at;
                    }
                    publish_ready(state,config,runtime,accepted.is_some());
                    if accepted.is_some() && crate::online_update::await_publication(shutdown,false).await.is_err() {
                        break End::Stop;
                    }
                    ready = true;
                    pending_receipts = runtime.receipts.pending().into();
                    state.failed_assignment=None;
                    state.previous_connection=runtime.last_cluster_identity();
                    if crate::cli::verbose() {
                        state.report("ready", json!({
                            "recovery_elapsed_ms":state.recovery_started.map(|started|started.elapsed().as_millis()),
                            "discovery_ms":(assigned_at-attempt_start).as_millis(),
                            "ws_ms":(websocket_at-assigned_at).as_millis(),
                            "ready_ms":(ready_at-websocket_at).as_millis(),
                            "active_ms":(active_at-ready_at).as_millis(),
                        }));
                    }
                    if state.recovery_started.is_none() || crate::cli::verbose(){
                        println!("Device {} connected", config.device_id);
                    }
                    if let Some(notice)=state.notice.take(){
                        let _=notice.send(state.recovery_started.unwrap_or(state.process_started).elapsed());
                    }
                    state.recovery_started=None;
                    heartbeat.reset();
                    continue;
                }
                match value.get("type").and_then(Value::as_str) {
                    Some("handoff")=>{
                        let offer=&value["offer"];
                        if let Some(source)=accepted.clone() && pending.is_none() && Instant::now()>=retry_at
                            && offer["source"]==json!(source) && offer["drain_id"].as_str().is_some_and(crate::cluster::identifier) {
                            assessment=None;
                            next_watch=Return::after(source.clone(),offer);
                            let mut feedback=failed_target.take();
                            let info=runtime.info();
                            let offer=offer.clone();
                            pending=Some(Box::pin(async move{
                                let attempt=candidate(network,config,source,offer,info,&mut feedback);
                                let result=tokio::time::timeout(RECOVERY_BUDGET,attempt).await.ok().flatten();
                                (result,feedback)
                            }));
                            state.report("handoff_started",json!({}));
                        }
                    }
                    Some("heartbeat") => {
                        awaiting=None;
                        fallback_armed=false;
                        let enabled = accepted.is_some() && value.get("idle_pong_ms").and_then(Value::as_u64) == Some(4000);
                        if enabled && !idle_pongs_enabled { idle_pong.reset(); }
                        idle_pongs_enabled = enabled;
                    }
                    Some("operation_ack") => {
                        runtime.acknowledge(&value);
                        if idle_pongs_enabled { idle_pong.reset(); }
                    }
                    Some("request") => {
                        if runtime.receive(&value, &sender, &active_ids).is_err() {
                            break End::Retry { was_ready: ready, reason: "Invalid request or send budget exceeded".into() };
                        }
                        if idle_pongs_enabled { idle_pong.reset(); }
                    }
                    _ => break End::Retry { was_ready: ready, reason: "Invalid Gateway message".into() },
                }
            }
        }
    };
    if let (
        Some(assignment),
        End::Retry {
            was_ready: false,
            reason,
        },
    ) = (&assignment, &outcome)
    {
        state.report(
            "cluster_handshake_failed",
            json!({
                "stage": if accepted.is_some() { "awaiting_active" } else { "awaiting_ready" },
                "node_id": assignment.node_id,
                "assignment_id": assignment.assignment_id,
                "accepted_generation": accepted.as_ref().map(|identity| identity.generation),
                "reason": reason,
            }),
        );
    }
    state.previous_connection = runtime.last_cluster_identity();
    if transport_interrupted
        && !ready
        && !state.retried_activation
        && state.failed_assignment.is_some()
        && accepted
            .as_ref()
            .is_some_and(|id| state.previous_connection.as_ref() == Some(id))
    {
        // The verified ready frame gave us the exact generation that Gate
        // can retire. Try the reachable endpoint once before reporting it
        // as failed and putting it into discovery cooldown.
        state.failed_assignment = None;
        state.retried_activation = true;
    }
    if let End::Retry {
        was_ready: true,
        reason,
    } = &outcome
    {
        state.last_interruption = Some(reason.clone());
        state.recovery_started = Some(Instant::now());
        state.start_notice();
        state.fast_core_attempts = 0;
        state.retried_activation = false;
        state.outage = if cfg!(target_os = "linux") && crate::online_update::supports_install() {
            random::hex_token::<16>().ok()
        } else {
            None
        };
        if let Some(token) = state.outage.as_deref() {
            let _ = crate::online_update::report(&format!("disconnected:{token}"));
        } else {
            let _ = crate::online_update::report("disconnected");
        }
        state.report("disconnected", json!({"reason":reason}));
    }
    if let Some(running) = &state.running {
        let mut status = state.local_status(config, "disconnected");
        if let Some(token) = &state.outage {
            status["outage"] = json!(token);
        }
        if let Err(error) = running.status(status) {
            eprintln!("Could not update local Agent readiness: {error}");
        }
    }
    runtime.unbind(generation);
    drop(sender);
    if !writer_finished {
        writer.abort();
        let _ = writer.await;
    }
    outcome
}

pub async fn run(
    network: &Network,
    config: &DeviceConfig,
    runtime: &Arc<Runtime>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_with_status(network, config, runtime, shutdown, None, None, false).await
}

pub(crate) async fn run_with_status(
    network: &Network,
    config: &DeviceConfig,
    runtime: &Arc<Runtime>,
    mut shutdown: watch::Receiver<bool>,
    running: Option<Arc<crate::binding::Running>>,
    trace: Option<crate::trace::Trace>,
    just_paired: bool,
) -> Result<()> {
    let mut delays = RetryDelays::new();
    let mut state = SessionState::new();
    if just_paired {
        state.pairing_discovery = 2;
    }
    state.running = running;
    state.trace = trace;
    state.start_notice();
    loop {
        let outcome = session(network, config, runtime, &mut shutdown, &mut state).await;
        match outcome {
            End::Stop => return Ok(()),
            End::Rediscover => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                delays.discovery_ms = FIRST_RETRY_MS;
            }
            End::Fatal(message) => return Err(Error::message(message)),
            End::Authorization(message) => {
                return Err(Error::AuthorizationRejected(message));
            }
            End::Retry { was_ready, reason } => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                let immediate = state.fast_deadline().is_some()
                    && (was_ready
                        || state.core_attempted
                            && state.failed_assignment.is_some()
                            && state.fast_core_attempts < 2);
                let wait = delays.next(state.core_attempted, was_ready, immediate);
                state.report("retry",json!({"reason":reason,"stage":if state.core_attempted {"core"}else{"discovery"},"backoff_ms":wait}));
                if crate::cli::verbose() {
                    eprintln!("{reason}; retrying in {:.1}s", wait as f64 / 1000.0);
                }
                let jitter = u64::from(u16::from_ne_bytes(random::bytes::<2>()?))
                    % if immediate { 200 } else { 1000 };
                let wait_for = Duration::from_millis(wait + jitter);
                let mut link = link::Link::new();
                let until = Instant::now() + wait_for;
                let mut updates = crate::online_update::Changes::session();
                loop {
                    tokio::select! {
                        _ = updates.changed(), if state.outage.is_some() => {
                            if let Some(token)=state.outage.as_deref() {
                                crate::online_update::offline::freeze(token,runtime,&mut shutdown).await;
                            }
                        }
                        _ = tokio::time::sleep_until(until) => break,
                        _ = interrupted(&mut shutdown) => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_secs(2)), if wait_for>Duration::from_secs(2) =>{
                            if link.changed(){
                                delays=RetryDelays::new();
                                break;
                            }
                        }
                    }
                }
                if let Some(token) = state.outage.as_deref() {
                    crate::online_update::offline::freeze(token, runtime, &mut shutdown).await;
                }
                if *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod admission_tests {
    #[test]
    fn pairing_deadlines_do_not_shortchange_saved_bindings_or_recovery() {
        let now = Instant::now();
        let mut state = SessionState::new();
        assert_eq!(state.discovery_deadline(now) - now, Duration::from_secs(20));
        state.pairing_discovery = 2;
        for seconds in [5, 7, 20, 20] {
            assert_eq!(
                state.discovery_deadline(now) - now,
                Duration::from_secs(seconds)
            );
        }
        state.recovery_started = Some(now);
        assert_eq!(state.discovery_deadline(now) - now, Duration::from_secs(3));
    }

    #[test]
    fn activation_deadline_preserves_attempt_window_and_absolute_budget() {
        let now = Instant::now();
        let original = now + Duration::from_secs(4);
        let absolute = now + Duration::from_secs(10);
        assert_eq!(
            bounded_activation_deadline(original, absolute, now),
            Some(original)
        );
        let tight = now + Duration::from_millis(1500);
        assert_eq!(
            bounded_activation_deadline(now + Duration::from_secs(1), tight, now),
            Some(tight)
        );
        assert_eq!(
            bounded_activation_deadline(original, now - Duration::from_millis(1), now),
            None
        );
    }

    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use futures_util::SinkExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    const TICKET: &str = "abcdefghijklmnopqrstuvwxyz0123456789_-ABCDE";
    const LONG_TOKEN: &str = "long-lived-device-token-must-only-reach-the-gate";

    #[test]
    fn discovery_and_core_failures_have_independent_backoff() {
        let mut delays = RetryDelays::new();
        for expected in [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            assert_eq!(delays.next(false, false, false), expected);
        }
        assert_eq!(delays.next(true, false, false), 1_000);
        assert_eq!(delays.next(false, false, false), 1_000);
        for expected in [2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            assert_eq!(delays.next(true, false, false), expected);
        }
        assert_eq!(delays.next(true, true, true), 0);
        assert_eq!(delays.next(true, false, false), 1_000);
    }

    #[tokio::test]
    async fn stale_reconnect_recovers_and_replays_pending_receipts() {
        const COUNT: usize = 32;
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        async fn next(
            socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        ) -> Value {
            let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(message.to_text().expect("JSON frame")).unwrap()
        }
        async fn send(
            socket: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            value: Value,
        ) {
            socket
                .send(Message::Text(value.to_string().into()))
                .await
                .unwrap();
        }
        let root = Directory(
            std::env::temp_dir().join(format!("rdh-replay-{}", random::hex_token::<12>().unwrap())),
        );
        std::fs::create_dir(&root.0).unwrap();
        let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core_address = core.local_addr().unwrap();
        let config = DeviceConfig::parse(json!({"gateway_url":"http://127.0.0.1:1",
            "discovery_url":format!("http://{}",gate.local_addr().unwrap()),"device_id":"replay-test",
            "token":LONG_TOKEN,"roots":{"work":root.0},"allow_write":true,"allow_shell":false})).unwrap();
        let audit = Arc::new(
            crate::audit::AuditLog::open(&root.0.join("audit"), "replay", 5 * 1024 * 1024, 3, true)
                .unwrap(),
        );
        let runtime = Runtime::new(
            config.clone(),
            crate::policy::Policy::default(),
            Some(audit.clone()),
        )
        .unwrap();
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let observed = requests.clone();
        let app = Router::new().route(
            "/agent/assign",
            post(move |Json(body): Json<Value>| {
                let observed = observed.clone();
                async move {
                    let mut requests = observed.lock().unwrap();
                    assert_eq!(body["device_id"], "replay-test");
                    requests.push(body.clone());
                    let count = requests.len();
                    // A generic 503 must keep the same reconnect proof and attempt.
                    let (status, response) = if count == 4 {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, json!({"error":"cluster_unavailable"}))
                    } else if count >= 5 && body.get("previous_connection").is_some() {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, json!({"error":"cluster_reconnect_stale"}))
                    } else {
                        (axum::http::StatusCode::OK, json!({
                            "version":2,"assignment_id":format!("assignment-{count}"),"node_id":"node","boot_id":"boot",
                            "agent_url":format!("ws://{core_address}"),"expires_at":4102444800.0,"access_ticket":TICKET
                        }))
                    };
                    (status, Json(response))
                }
            }),
        );
        let gate_task = tokio::spawn(async move { axum::serve(gate, app).await.unwrap() });
        let peer_audit = audit.clone();
        let core_task = tokio::spawn(async move {
            let mut audit_before = Value::Null;
            for generation in 0..=3 {
                let (stream, _) = core.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let hello = next(&mut socket).await;
                let instance = hello["info"]["capabilities"]["operation_receipts"]["instance_id"]
                    .as_str()
                    .unwrap();
                let identity = json!({"device_id":"replay-test","node_id":"node","boot_id":"boot",
                    "connection_id":format!("connection-{generation}"),"generation":generation,"instance_id":instance});
                if generation == 0 {
                    // A rolling restart on a legacy Core rejects the previous boot.
                    socket
                        .close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: CloseCode::Policy,
                            reason: "Cluster handshake required".into(),
                        }))
                        .await
                        .unwrap();
                    continue;
                }
                if generation == 2 {
                    // Core has claimed a new generation, but the socket drops
                    // before the Agent receives its ready frame; Core retires it.
                    socket.close(None).await.unwrap();
                    continue;
                }
                send(&mut socket, json!({"type":"ready","cluster":identity})).await;
                assert_eq!(
                    next(&mut socket).await,
                    json!({"type":"ready_ack","cluster":identity})
                );
                send(&mut socket, json!({"type":"active","cluster":identity})).await;
                if generation == 1 {
                    // Real effects and ordinary replies succeed one at a time.
                    // The peer intentionally withholds completion ACKs, as a
                    // lost ACK or failed receipt persistence can do in practice.
                    for index in 0..COUNT {
                        let operation_id = format!("{index:032x}");
                        send(&mut socket,json!({"type":"request","id":format!("write-{index}"),"cluster":identity,
                            "operation":"write_file","execution_budget_ms":5000,
                            "operation_receipt":{"operation_id":operation_id,"instance_id":instance},
                            "params":{"root":"work","path":format!("file-{index}"),"content":format!("effect-{index}")}})).await;
                        let mut receipt = false;
                        let mut result = false;
                        while !receipt || !result {
                            let value = next(&mut socket).await;
                            if value["type"] == "operation_result" {
                                assert_eq!(value["operation_id"], operation_id);
                                assert_eq!(value["execution_state"], "succeeded");
                                receipt = true;
                            } else {
                                assert_eq!(value["id"], format!("write-{index}"));
                                assert!(value["result"]["sha256"].is_string(), "{value}");
                                result = true;
                            }
                        }
                    }
                    audit_before = peer_audit.stats()["written"].clone();
                    socket.close(None).await.unwrap();
                } else {
                    let mut completed = HashSet::new();
                    // This current-thread test gives the Agent no concurrent
                    // writer thread during binding. Replay must wait for its
                    // existing 16-frame queue instead of synchronously filling it.
                    for _ in 0..COUNT {
                        let receipt = next(&mut socket).await;
                        assert_eq!(receipt["type"], "operation_result");
                        assert_eq!(receipt["execution_state"], "succeeded");
                        assert!(
                            completed.insert(receipt["operation_id"].as_str().unwrap().to_owned())
                        );
                        send(&mut socket,json!({"type":"operation_ack","operation_id":receipt["operation_id"],"instance_id":instance})).await;
                    }
                    assert_eq!(completed.len(), COUNT);
                    assert_eq!(
                        peer_audit.stats()["written"],
                        audit_before,
                        "replay must not audit or execute another mutation"
                    );
                    socket
                        .send(Message::Close(Some(
                            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                code: CloseCode::Policy,
                                reason: "fixture complete".into(),
                            },
                        )))
                        .await
                        .unwrap();
                }
            }
        });
        let network = Network::new(None, None, "", None).unwrap();
        let (_stop, shutdown) = watch::channel(false);
        let trace_path = root.0.join("reconnect.jsonl");
        let outcome = tokio::time::timeout(
            Duration::from_secs(9),
            crate::trace::capture(Some(&trace_path), |trace| {
                run_with_status(&network, &config, &runtime, shutdown, None, trace, false)
            }),
        )
        .await
        .expect("Agent should reconnect without restarting");
        assert!(matches!(outcome, Err(Error::AuthorizationRejected(_))));
        core_task.await.unwrap();
        let requests = requests.lock().unwrap().clone();
        let mut counts = [0; 4];
        for line in std::fs::read_to_string(trace_path).unwrap().lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let raw: Value = serde_json::from_str(event["raw"].as_str().unwrap()).unwrap();
            let index = match (event["direction"].as_str(), raw["type"].as_str()) {
                (Some("in"), Some("request")) => 0,
                (Some("out"), Some("result")) => 1,
                (Some("out"), Some("operation_result")) => 2,
                (Some("in"), Some("operation_ack")) => 3,
                _ => panic!("unexpected trace event: {line}"),
            };
            counts[index] += 1;
        }
        assert_eq!(counts, [COUNT, COUNT, COUNT * 2, COUNT]);
        assert_eq!(requests.len(), 6);
        assert!(requests[0].get("previous_connection").is_none());
        assert_ne!(requests[0]["attempt_id"], requests[1]["attempt_id"]);
        assert_eq!(requests[0]["instance_id"], requests[1]["instance_id"]);
        let requests = &requests[1..];
        assert!(requests[0].get("previous_connection").is_none());
        assert_eq!(requests[1]["previous_connection"]["generation"], 1);
        assert_eq!(
            requests[2]["previous_connection"],
            requests[1]["previous_connection"]
        );
        assert_eq!(requests[2]["failed_assignment_id"], "assignment-3");
        assert_eq!(requests[3], requests[2]);
        assert!(requests[4].get("previous_connection").is_none());
        assert!(requests[4]["failed_assignment_id"].is_null());
        assert_ne!(requests[4]["attempt_id"], requests[3]["attempt_id"]);
        assert!(
            requests
                .iter()
                .all(|r| r["instance_id"] == runtime.receipts.instance_id)
        );
        assert_eq!(runtime.last_cluster_identity().unwrap().generation, 3);
        assert!(runtime.receipts.pending().is_empty());
        for index in 0..COUNT {
            assert_eq!(
                std::fs::read_to_string(root.0.join(format!("file-{index}"))).unwrap(),
                format!("effect-{index}")
            );
        }
        assert!(runtime.shutdown().await);
        gate_task.abort();
        let _ = gate_task.await;
    }

    #[tokio::test]
    async fn discovery_binds_instance_and_core_receives_only_the_ticket() {
        let gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core_address = core.local_addr().unwrap();
        let config = DeviceConfig {
            gateway_url: "http://127.0.0.1:1".into(),
            discovery_url: Some(format!("http://{}", gate.local_addr().unwrap())),
            device_id: "admission-test".into(),
            token: LONG_TOKEN.into(),
            roots: crate::config::local_roots(&[format!(
                "work={}",
                std::env::temp_dir().display()
            )])
            .unwrap(),
            allow_write: false,
            access_state: None,
            allow_shell: false,
            shell: "/bin/sh".into(),
            max_processes: 1,
            max_process_seconds: 10,
        };
        let policy = crate::policy::Policy::parse(&json!({"version":1}), &config).unwrap();
        let runtime = Runtime::new(config.clone(), policy, None).unwrap();
        let expected_instance = runtime.receipts.instance_id.clone();
        let (observed, mut observations) = tokio::sync::mpsc::unbounded_channel();
        let returned_assignment = Arc::new(Mutex::new(
            json!({"version":2,"assignment_id":"assignment","node_id":"node","boot_id":"boot","agent_url":format!("ws://{core_address}"),"expires_at":4102444800.0,"access_ticket":TICKET}),
        ));
        let gate_assignment = Arc::clone(&returned_assignment);
        let app = Router::new().route(
            "/agent/assign",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let observed = observed.clone();
                let assignment = gate_assignment.lock().unwrap().clone();
                async move {
                    observed.send((headers, body)).unwrap();
                    Json(assignment)
                }
            }),
        );
        let gate_task = tokio::spawn(async move { axum::serve(gate, app).await.unwrap() });
        let core_task = tokio::spawn(async move {
            let (stream, _) = core.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    assert_eq!(
                        request.headers()["authorization"],
                        format!("Bearer {TICKET}")
                    );
                    assert!(!format!("{request:?}").contains(LONG_TOKEN));
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let hello = socket.next().await.unwrap().unwrap();
            let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
            assert_eq!(hello["version"], 1);
            assert_eq!(hello["cluster"]["version"], 1);
            assert!(hello["cluster"].get("access_ticket").is_none());
            let identity = json!({"device_id":"admission-test","node_id":"node","boot_id":"boot",
                "connection_id":"connection","generation":1,
                "instance_id":hello["info"]["capabilities"]["operation_receipts"]["instance_id"]});
            tokio::time::sleep(Duration::from_millis(1500)).await;
            socket
                .send(Message::Text(
                    json!({"type":"ready","cluster":identity})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let acknowledgement = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(acknowledgement.to_text().unwrap()).unwrap(),
                json!({"type":"ready_ack","cluster":identity})
            );
            tokio::time::sleep(Duration::from_millis(900)).await;
            socket
                .send(Message::Text(
                    json!({"type":"active","cluster":identity})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            socket
                .send(Message::Close(Some(
                    tokio_tungstenite::tungstenite::protocol::CloseFrame {
                        code: CloseCode::Policy,
                        reason: "fixture complete".into(),
                    },
                )))
                .await
                .unwrap();
        });
        let network = Network::new(None, None, "", None).unwrap();
        let (_stop, mut shutdown) = watch::channel(false);
        let mut state = SessionState::new();
        state.recovery_started = Some(Instant::now() - RECOVERY_BUDGET + Duration::from_secs(8));
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            session(&network, &config, &runtime, &mut shutdown, &mut state),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, End::Fatal(_) | End::Authorization(_)));
        let (headers, body) = observations.recv().await.unwrap();
        assert_eq!(headers["authorization"], format!("Bearer {LONG_TOKEN}"));
        assert_eq!(headers["x-rdh-agent-transport"], "direct-ip-v2");
        assert_eq!(body["instance_id"], expected_instance);
        assert_eq!(body["device_id"], "admission-test");
        assert_eq!(body["attempt_id"].as_str().unwrap().len(), 32);
        core_task.await.unwrap();
        // Invalid discovery replies must finish before any Core TCP connection,
        // without falling back to the configured long-lived bearer.
        let forbidden_core = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = returned_assignment.lock().unwrap().clone();
        for ticket in [None, Some(""), Some("malformed-ticket")] {
            let mut invalid = base.clone();
            invalid["agent_url"] = format!("ws://{}", forbidden_core.local_addr().unwrap()).into();
            match ticket {
                Some(ticket) => invalid["access_ticket"] = ticket.into(),
                None => {
                    invalid.as_object_mut().unwrap().remove("access_ticket");
                }
            }
            *returned_assignment.lock().unwrap() = invalid;
            let mut state = SessionState::new();
            tokio::select! {
                _ = forbidden_core.accept() => panic!("invalid ticket reached Core"),
                result = tokio::time::timeout(Duration::from_secs(5), session(&network, &config, &runtime, &mut shutdown, &mut state)) => {
                    assert!(matches!(result.unwrap(), End::Fatal(_) | End::Authorization(_) | End::Retry { .. }));
                }
            }
        }
        gate_task.abort();
    }
}
