//! Applies an arbitrary committed Raft entry to a metadata store. A leader
//! with a bug, or a corrupted log that passed its checksum, could hand any
//! bytes to apply: it may refuse them, but must not panic.
#![no_main]

use libfuzzer_sys::fuzz_target;
use minikv::coordinator::metadata::MetadataStore;
use minikv::coordinator::state::{Command, apply};
use std::sync::OnceLock;

static STORE: OnceLock<Option<(tempfile::TempDir, MetadataStore)>> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let store = STORE.get_or_init(|| {
        let dir = tempfile::tempdir().ok()?;
        let store = MetadataStore::open(dir.path().join("meta")).ok()?;
        Some((dir, store))
    });
    let Some((_, store)) = store else { return };

    let decoded = Command::decode(data);
    let applied = apply(store, 1, 1, data);
    if data.is_empty() {
        assert!(applied.is_ok());
    } else if decoded.is_err() {
        assert!(applied.is_err());
    }
    if let Ok(command) = decoded {
        let encoded = command.encode().expect("encode a decoded command");
        Command::decode(&encoded).expect("decode a command just encoded");
    }
});
