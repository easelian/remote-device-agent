//! Opt-in wire payloads. The normal activity renderer never touches these bytes.
use crate::error::{Error, Result};
use std::{
    io::{BufWriter, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Bytes;

const QUEUE_BYTES: usize = 8 * 1024 * 1024;
const QUEUE_RECORDS: usize = 128;

#[derive(Clone)]
pub(crate) struct Trace {
    tx: mpsc::Sender<Record>,
    bytes: Arc<Semaphore>,
    incomplete: Arc<AtomicBool>,
}
struct Record {
    time: SystemTime,
    direction: &'static str,
    frame: &'static str,
    raw: Bytes,
    _permit: OwnedSemaphorePermit,
}

pub(crate) struct Pending<'a> {
    slot: mpsc::Permit<'a, Record>,
    record: Record,
}
impl Pending<'_> {
    pub(crate) fn commit(self) {
        self.slot.send(self.record);
    }
}

impl Trace {
    // Reserve before socket send, commit only on success. No await or possible
    // cancellation between a successful send and submitting the response.
    pub(crate) fn reserve(
        &self,
        direction: &'static str,
        frame: &'static str,
        raw: Bytes,
    ) -> Option<Pending<'_>> {
        if self.incomplete.load(Ordering::Relaxed) {
            return None;
        }
        let time = SystemTime::now();
        let (Ok(permit), Ok(slot)) = (
            self.bytes.clone().try_acquire_many_owned(raw.len() as u32),
            self.tx.try_reserve(),
        ) else {
            if !self.incomplete.swap(true, Ordering::Relaxed) {
                eprintln!("RPC trace incomplete, recording stopped: queue full or writer closed");
            }
            return None;
        };
        Some(Pending {
            slot,
            record: Record {
                time,
                direction,
                frame,
                raw,
                _permit: permit,
            },
        })
    }
}

fn write_records(file: impl Write, mut rx: mpsc::Receiver<Record>) -> Result<()> {
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    while let Some(r) = rx.blocking_recv() {
        let us = r
            .time
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        // Encode the original UTF-8 as a JSON string, retaining whitespace,
        // escaping, key order, duplicate keys and the exact numeric spelling.
        let raw = std::str::from_utf8(&r.raw).map_err(|_| Error::message("Non-UTF8 RPC"))?;
        write!(
            out,
            r#"{{"ts_us":{us},"direction":"{}","frame":"{}","raw":"#,
            r.direction, r.frame
        )?;
        serde_json::to_writer(&mut out, raw)?;
        out.write_all(b"}\n")?;
        if rx.is_empty() {
            out.flush()?;
        }
    }
    out.flush()?;
    Ok(())
}

pub(crate) async fn capture<F: Future<Output = Result<()>>>(
    path: Option<&Path>,
    run: impl FnOnce(Option<Trace>) -> F,
) -> Result<()> {
    let Some(path) = path else {
        return run(None).await;
    };
    let file = crate::storage::create_private_file(path)
        .map_err(|e| Error::message(format!("Cannot create RPC trace {}: {e}", path.display())))?;
    eprintln!(
        "Recording complete RPC payloads to {}. This file may contain sensitive data.",
        path.display()
    );
    let (tx, rx) = mpsc::channel(QUEUE_RECORDS);
    let writer = tokio::task::spawn_blocking(move || {
        write_records(file, rx).map_err(|e| {
            let message = format!("RPC trace incomplete, recording stopped: {e}");
            eprintln!("{message}");
            Error::message(message)
        })
    });
    let incomplete = Arc::new(AtomicBool::new(false));
    let result = run(Some(Trace {
        incomplete: incomplete.clone(),
        tx,
        bytes: Arc::new(Semaphore::new(QUEUE_BYTES)),
    }))
    .await;
    let written = writer
        .await
        .map_err(|_| Error::message("RPC trace writer failed"))?;
    result.and(written)?;
    if incomplete.load(Ordering::Relaxed) {
        return Err(Error::message("RPC trace incomplete"));
    }
    Ok(())
}

#[test]
fn saturated_trace_stops_without_waiting_for_disk() {
    let (tx, _rx) = mpsc::channel(1);
    let trace = Trace {
        tx,
        bytes: Arc::new(Semaphore::new(8)),
        incomplete: Arc::new(AtomicBool::new(false)),
    };
    trace
        .reserve("in", "text", Bytes::from_static(b"a"))
        .unwrap()
        .commit();
    assert!(
        trace
            .reserve("out", "text", Bytes::from_static(b"b"))
            .is_none()
    );
    assert!(trace.incomplete.load(Ordering::Relaxed));
}
