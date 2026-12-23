//! A bounded replay fence scoped to the binding. Only the stream, sequence
//! and opaque operation ID are needed. Claims precede external side effects.
use super::{Error, ReceiptError, Result};
use crate::storage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const HISTORY: usize = 256;
const STREAMS: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    stream: String,
    sequence: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Window {
    retired: u64,
    seen: BTreeMap<u64, String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileState {
    streams: BTreeMap<String, Window>,
}

fn store(path: &Path, ticket: Ticket, operation: &str) -> Result<bool> {
    let lock_path = path.with_extension("sequence-lock");
    let file = match storage::open_private_file(&lock_path, true) {
        Ok(file) => file,
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => {
            storage::create_private_file(&lock_path)?
        }
        Err(e) => return Err(e),
    };
    // Explicit unlock matters when another thread forks during a claim.
    // The child can retain the open file description until exec.
    struct Unlock(std::fs::File);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = self.0.unlock();
        }
    }
    let until = std::time::Instant::now() + std::time::Duration::from_millis(50);
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
            Err(_) => return Err(Error::message("Sequence lock unavailable")),
        }
    }
    let mut guard = Unlock(file);
    let initialized = guard.0.metadata()?.len() != 0;
    let mut state: FileState = match storage::read_private(path) {
        Ok(bytes) => {
            let (sum, body) = bytes
                .split_at_checked(32)
                .ok_or_else(|| Error::message("Truncated sequence state"))?;
            if sum != &Sha256::digest(body)[..] {
                return Err(Error::message("Corrupt sequence state"));
            }
            serde_json::from_slice(body)?
        }
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound && !initialized => {
            FileState::default()
        }
        Err(e) => return Err(e),
    };
    if state
        .streams
        .values()
        .any(|w| w.seen.values().any(|id| id == operation))
    {
        return Ok(false);
    }
    if state.streams.len() >= STREAMS && !state.streams.contains_key(&ticket.stream) {
        return Err(Error::message("Sequence stream capacity exceeded"));
    }
    let window = state.streams.entry(ticket.stream).or_default();
    if ticket.sequence <= window.retired || window.seen.contains_key(&ticket.sequence) {
        return Ok(false);
    }
    window.seen.insert(ticket.sequence, operation.to_owned());
    if window.seen.len() > HISTORY {
        window.retired = window.seen.pop_first().expect("non-empty window").0;
        if window.retired == ticket.sequence {
            return Ok(false);
        }
    }
    let body = serde_json::to_vec(&state)?;
    let mut frame = Sha256::digest(&body).to_vec();
    frame.extend_from_slice(&body);
    storage::write_private_replace(path, &frame)?;
    if !initialized {
        guard.0.write_all(b"1")?;
        guard.0.sync_all()?;
    }
    Ok(true)
}

pub(super) fn claim(
    path: Option<&PathBuf>,
    value: &serde_json::Value,
    operation: &str,
) -> std::result::Result<(), ReceiptError> {
    let unavailable = || {
        ReceiptError::new(
            "operation_recovery_unavailable",
            "Cannot durably claim this operation",
            "not_sent",
        )
    };
    let ticket: Ticket = serde_json::from_value(value.clone()).map_err(|_| unavailable())?;
    if ticket.sequence == 0
        || ticket.stream.len() != 32
        || !ticket
            .stream
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(unavailable());
    }
    match store(path.ok_or_else(unavailable)?, ticket, operation) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ReceiptError::new(
            "operation_unavailable",
            "Operation previously claimed or retired",
            "unknown",
        )),
        Err(_) => Err(unavailable()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn reload_out_of_order_replay_and_truncation() {
        let root = std::env::temp_dir().join(crate::random::hex_token::<16>().unwrap());
        storage::create_private_dir(&root).unwrap();
        let path = root.join("device.sequence");
        let ticket = |sequence| Ticket {
            sequence,
            stream: "1".repeat(32),
        };
        let record = |n| format!("{n:032x}");
        for n in [3, 1, 2] {
            assert!(store(&path, ticket(n), &record(n)).unwrap());
        }
        assert!(!store(&path, ticket(3), &record(10)).unwrap());
        assert!(!store(&path, ticket(8), &record(3)).unwrap());
        for n in 4..=260 {
            assert!(store(&path, ticket(n), &record(n)).unwrap());
        }
        assert!(!store(&path, ticket(1), &record(1)).unwrap());
        let mut damaged = storage::read_private(&path).unwrap();
        damaged[0] ^= 1;
        storage::write_private_replace(&path, &damaged).unwrap();
        assert!(store(&path, ticket(261), &record(261)).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(store(&path, ticket(261), &record(261)).is_err());
        storage::write_private_replace(&path, b"{").unwrap();
        assert!(store(&path, ticket(261), &record(261)).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
