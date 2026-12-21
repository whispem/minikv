//! Opens a Raft log and a Raft state file holding arbitrary bytes. Opening
//! may fail, but must not panic; when it succeeds, an appended entry must be
//! there after a reopen.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use minikv::common::raft::LogEntry;
use minikv::coordinator::raft_storage::{FORMAT_VERSION, LOG_MAGIC, RaftStorage, STATE_MAGIC};

#[derive(Arbitrary, Debug)]
struct Input {
    log_header: bool,
    log_base: (u64, u64),
    log: Vec<u8>,
    state_header: bool,
    state: Option<Vec<u8>>,
}

fn with_header(header: bool, magic: [u8; 8], body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    if header {
        bytes.extend_from_slice(&magic);
        bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    }
    bytes.extend_from_slice(body);
    bytes
}

fuzz_target!(|input: Input| {
    let Ok(dir) = tempfile::tempdir() else { return };
    let mut body = Vec::new();
    if input.log_header {
        body.extend_from_slice(&input.log_base.0.to_le_bytes());
        body.extend_from_slice(&input.log_base.1.to_le_bytes());
    }
    body.extend_from_slice(&input.log);
    let log = with_header(input.log_header, LOG_MAGIC, &body);
    if std::fs::write(dir.path().join("log"), &log).is_err() {
        return;
    }
    if let Some(state) = &input.state {
        let state = with_header(input.state_header, STATE_MAGIC, state);
        if std::fs::write(dir.path().join("state"), state).is_err() {
            return;
        }
    }

    let Ok((mut storage, _, log)) = RaftStorage::open(dir.path()) else {
        return;
    };
    let Some(next) = log.last_index().checked_add(1) else {
        return;
    };
    let entry = LogEntry {
        term: 1,
        index: next,
        data: b"after".to_vec(),
    };
    if storage.append(std::slice::from_ref(&entry)).is_err() {
        return;
    }
    drop(storage);

    let (_, _, reopened) = RaftStorage::open(dir.path()).expect("reopen after append");
    let last = reopened.get(next).expect("appended entry");
    assert_eq!((last.index, &last.data), (entry.index, &entry.data));
});
