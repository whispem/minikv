//! Writes entries to a WAL, damages the file in arbitrary ways and reopens
//! it. Opening must never panic, a replay must succeed after a successful
//! open, and while the file is undamaged it must return exactly the entries
//! that were appended.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use minikv::volume::wal::{Wal, WalOp};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

#[derive(Arbitrary, Debug)]
enum Op {
    Put {
        key: String,
        value: Vec<u8>,
    },
    Delete {
        key: String,
    },
    Reopen,
    /// An entry in the WAL layout, with its CRC32 right or wrong.
    Raw {
        sequence: u64,
        op: u8,
        key: Vec<u8>,
        value: Vec<u8>,
        good_crc: bool,
    },
    Garbage(Vec<u8>),
    Cut(u16),
    Flip(u16, u8),
}

#[derive(Debug, PartialEq)]
enum Expected {
    Put(String, Vec<u8>),
    Delete(String),
}

fn raw_entry(sequence: u64, op: u8, key: &[u8], value: &[u8], good_crc: bool) -> Vec<u8> {
    let mut entry = b"WAL1".to_vec();
    entry.extend_from_slice(&sequence.to_le_bytes());
    entry.push(op);
    entry.extend_from_slice(&(key.len() as u32).to_le_bytes());
    entry.extend_from_slice(&(value.len() as u32).to_le_bytes());
    entry.extend_from_slice(key);
    entry.extend_from_slice(value);
    let crc = crc32fast::hash(&entry[4..]) ^ u32::from(!good_crc);
    entry.extend_from_slice(&crc.to_le_bytes());
    entry
}

fn damage(path: &Path, op: &Op) -> std::io::Result<()> {
    let mut bytes = std::fs::read(path).unwrap_or_default();
    match op {
        Op::Raw {
            sequence,
            op,
            key,
            value,
            good_crc,
        } => bytes.extend(raw_entry(*sequence, *op, key, value, *good_crc)),
        Op::Garbage(garbage) => bytes.extend_from_slice(garbage),
        Op::Cut(at) => bytes.truncate(usize::from(*at)),
        Op::Flip(at, mask) if !bytes.is_empty() => {
            let at = usize::from(*at) % bytes.len();
            bytes[at] ^= mask | 1;
        }
        _ => {}
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?
        .write_all(&bytes)
}

fn replay(path: &Path) -> minikv::Result<Vec<Expected>> {
    let mut entries = Vec::new();
    Wal::replay(path, |entry| {
        entries.push(match entry.op {
            WalOp::Put { key, value } => Expected::Put(key, value),
            WalOp::Delete { key } => Expected::Delete(key),
        });
        Ok(())
    })?;
    Ok(entries)
}

fuzz_target!(|ops: Vec<Op>| {
    let Ok(dir) = tempfile::tempdir() else { return };
    let path = dir.path().join("wal.log");
    let mut wal: Option<Wal> = None;
    let mut expected = Vec::new();
    let mut damaged = false;

    for op in ops.iter().chain(std::iter::once(&Op::Reopen)) {
        match op {
            Op::Put { .. } | Op::Delete { .. } => {
                if wal.is_none() {
                    match Wal::open(&path) {
                        Ok(opened) => wal = Some(opened),
                        Err(_) if damaged => return,
                        Err(e) => panic!("open of an undamaged wal: {}", e),
                    }
                }
                let Some(open) = wal.as_mut() else { return };
                let written = match op {
                    Op::Put { key, value } => open
                        .append_put(key, value)
                        .map(|_| Expected::Put(key.clone(), value.clone())),
                    Op::Delete { key } => open
                        .append_delete(key)
                        .map(|_| Expected::Delete(key.clone())),
                    _ => unreachable!(),
                };
                if let Ok(entry) = written {
                    expected.push(entry);
                }
            }
            Op::Reopen => {
                wal = None;
                match Wal::open(&path) {
                    Ok(_) => {}
                    Err(_) if damaged => return,
                    Err(e) => panic!("open of an undamaged wal: {}", e),
                }
                match replay(&path) {
                    Ok(entries) if !damaged => assert_eq!(entries, expected),
                    Ok(_) => {}
                    Err(e) => panic!("replay after a successful open: {}", e),
                }
            }
            _ => {
                wal = None;
                damaged = true;
                if damage(&path, op).is_err() {
                    return;
                }
            }
        }
    }
});
