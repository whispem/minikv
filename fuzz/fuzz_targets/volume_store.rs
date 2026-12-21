//! Writes and deletes keys on a volume store, compacts it, damages its
//! segment files in arbitrary ways and reopens it. Nothing may panic. While
//! no file is damaged, every key must read back as last written; after
//! damage, a read may fail or find nothing, but a value it returns must be
//! one that was written for that key.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use minikv::volume::blob::BlobStore;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const KEYS: [&str; 4] = ["a", "photos/cat.png", "k3", "x/y/z"];

#[derive(Arbitrary, Debug)]
enum Op {
    Put { key: u8, value: Vec<u8> },
    Delete { key: u8 },
    Reopen,
    Compact,
    Cut { file: u8, at: u16 },
    Flip { file: u8, at: u16, mask: u8 },
    Garbage { file: u8, bytes: Vec<u8> },
}

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(path);
        }
    }
}

fn damage(root: &Path, op: &Op) {
    let mut found = Vec::new();
    files(root, &mut found);
    found.sort();
    let file = match op {
        Op::Cut { file, .. } | Op::Flip { file, .. } | Op::Garbage { file, .. } => *file,
        _ => return,
    };
    if found.is_empty() {
        return;
    }
    let path = &found[usize::from(file) % found.len()];
    let mut bytes = std::fs::read(path).unwrap_or_default();
    match op {
        Op::Cut { at, .. } => bytes.truncate(usize::from(*at)),
        Op::Flip { at, mask, .. } if !bytes.is_empty() => {
            let at = usize::from(*at) % bytes.len();
            bytes[at] ^= mask | 1;
        }
        Op::Garbage { bytes: garbage, .. } => bytes.extend_from_slice(garbage),
        _ => {}
    }
    let _ = std::fs::write(path, bytes);
}

fn check(
    store: &BlobStore,
    latest: &HashMap<&str, Vec<u8>>,
    written: &HashMap<&str, Vec<Vec<u8>>>,
    damaged: bool,
) {
    for key in KEYS {
        match store.get(key) {
            Ok(value) if !damaged => assert_eq!(value.as_ref(), latest.get(key), "{}", key),
            Ok(Some(value)) => assert!(
                written.get(key).is_some_and(|all| all.contains(&value)),
                "{} returned a value never written",
                key
            ),
            Ok(None) => {}
            Err(e) => assert!(damaged, "read of {} with no damage: {}", key, e),
        }
    }
}

fuzz_target!(|ops: Vec<Op>| {
    let Ok(dir) = tempfile::tempdir() else { return };
    let data = dir.path().join("data");
    let mut latest: HashMap<&str, Vec<u8>> = HashMap::new();
    let mut written: HashMap<&str, Vec<Vec<u8>>> = HashMap::new();
    let mut damaged = false;
    let mut store: Option<BlobStore> = None;

    for op in ops.iter().chain(std::iter::once(&Op::Reopen)) {
        match op {
            Op::Put { .. } | Op::Delete { .. } | Op::Reopen | Op::Compact => {
                if store.is_none() || matches!(op, Op::Reopen) {
                    drop(store.take());
                    match BlobStore::open(&data) {
                        Ok(opened) => store = Some(opened),
                        Err(_) if damaged => return,
                        Err(e) => panic!("open with no damage: {}", e),
                    }
                }
                let Some(open) = store.as_mut() else { return };
                match op {
                    Op::Put { key, value } => {
                        let key = KEYS[usize::from(*key) % KEYS.len()];
                        written.entry(key).or_default().push(value.clone());
                        match open.put(key, value) {
                            Ok(()) => {
                                latest.insert(key, value.clone());
                            }
                            Err(e) => panic!("put of {}: {}", key, e),
                        }
                    }
                    Op::Delete { key } => {
                        let key = KEYS[usize::from(*key) % KEYS.len()];
                        match open.delete(key) {
                            Ok(()) => {
                                latest.remove(key);
                            }
                            Err(e) => panic!("delete of {}: {}", key, e),
                        }
                    }
                    Op::Compact => {
                        let compacted = open.seal().and_then(|sealed| {
                            for segment in sealed {
                                open.compact_segment(segment)?;
                            }
                            Ok(())
                        });
                        if let Err(e) = compacted {
                            assert!(damaged, "compaction with no damage: {}", e);
                            return;
                        }
                    }
                    _ => {}
                }
                check(open, &latest, &written, damaged);
            }
            _ => {
                store = None;
                damaged = true;
                damage(dir.path(), op);
            }
        }
    }
});
