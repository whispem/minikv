//! The Raft log and the Raft state of a coordinator, on disk.
//!
//! `log` starts with [`LOG_MAGIC`], the format version, and the index and
//! term of the last entry in the snapshot (0 and 0 before the first
//! compaction). One record per entry follows: its length (u32), its CRC32
//! (u32), and the entry encoded with postcard. Each append is fsynced before
//! it returns. A compaction writes the entries kept to `log.tmp`, fsyncs it
//! and renames it over `log`.
//!
//! On open, a record cut short at the end of the file, or followed only by
//! zeros, is a write that a crash interrupted: it is dropped. Any other
//! unreadable record is corruption, and the log does not open: dropping it
//! could lose entries that a majority acknowledged.
//!
//! `state` holds the current term and vote: [`STATE_MAGIC`], the version, a
//! CRC32 and the postcard body. It is replaced atomically (written to
//! `state.tmp`, fsynced, renamed, directory fsynced).
//!
//! minikv 2.x wrote both files with bincode and without a header; 3.0.0
//! refuses them with an error that says so.

use crate::common::raft::LogEntry;
use crate::common::{Result, crc32};
use crate::coordinator::raft_log::RaftLog;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const LOG_MAGIC: [u8; 8] = *b"MKVRLOG\0";
pub const STATE_MAGIC: [u8; 8] = *b"MKVRSTA\0";
pub const FORMAT_VERSION: u32 = 3;

const FILE_HEADER: usize = 12;
/// The file header, then the index and the term of the snapshot.
const LOG_HEADER: usize = FILE_HEADER + 16;
const RECORD_HEADER: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardState {
    pub term: u64,
    pub voted_for: Option<String>,
}

pub struct RaftStorage {
    dir: PathBuf,
    log_file: File,
    base_index: u64,
    offsets: Vec<u64>,
    end: u64,
}

fn raft_error(message: String) -> crate::Error {
    crate::Error::Raft(message)
}

fn file_header(magic: [u8; 8]) -> [u8; FILE_HEADER] {
    let mut header = [0u8; FILE_HEADER];
    header[..8].copy_from_slice(&magic);
    header[8..].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header
}

fn log_header(base_index: u64, base_term: u64) -> [u8; LOG_HEADER] {
    let mut header = [0u8; LOG_HEADER];
    header[..FILE_HEADER].copy_from_slice(&file_header(LOG_MAGIC));
    header[FILE_HEADER..FILE_HEADER + 8].copy_from_slice(&base_index.to_le_bytes());
    header[FILE_HEADER + 8..].copy_from_slice(&base_term.to_le_bytes());
    header
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Checks the header of a file, which must hold at least `FILE_HEADER` bytes.
fn check_header(path: &Path, bytes: &[u8], magic: [u8; 8]) -> Result<()> {
    if bytes.len() < FILE_HEADER || bytes[..8] != magic {
        return Err(raft_error(format!(
            "{} was not written by minikv 3: minikv 2.x wrote its Raft files with \
             bincode, which 3.0.0 does not read; start this coordinator with an empty \
             directory, or read it with minikv 2.0.2",
            path.display()
        )));
    }
    let mut version = [0u8; 4];
    version.copy_from_slice(&bytes[8..FILE_HEADER]);
    let version = u32::from_le_bytes(version);
    if version != FORMAT_VERSION {
        return Err(raft_error(format!(
            "{} has format version {}; this minikv reads version {}",
            path.display(),
            version,
            FORMAT_VERSION
        )));
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// How a scan of the log ended.
enum LogEnd {
    /// After the last record.
    Clean,
    /// At a record that a crash interrupted.
    Torn(usize),
}

/// Reads the records of a log file after its header; the first must be
/// entry `base_index + 1`.
fn scan(path: &Path, bytes: &[u8], base_index: u64) -> Result<(Vec<LogEntry>, Vec<u64>, LogEnd)> {
    let mut entries = Vec::new();
    let mut offsets = Vec::new();
    let mut pos = LOG_HEADER;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let torn = || rest.iter().all(|&b| b == 0);
        if rest.len() < RECORD_HEADER {
            return Ok((entries, offsets, LogEnd::Torn(pos)));
        }
        let mut len = [0u8; 4];
        len.copy_from_slice(&rest[..4]);
        let len = u32::from_le_bytes(len) as usize;
        let mut checksum = [0u8; 4];
        checksum.copy_from_slice(&rest[4..8]);
        let checksum = u32::from_le_bytes(checksum);
        let Some(body) = rest.get(RECORD_HEADER..RECORD_HEADER + len) else {
            return Ok((entries, offsets, LogEnd::Torn(pos)));
        };
        let is_last = RECORD_HEADER + len == rest.len();
        let entry = if crc32(body) == checksum {
            postcard::from_bytes::<LogEntry>(body).ok()
        } else {
            None
        };
        match entry {
            Some(entry)
                if Some(entry.index) == base_index.checked_add(entries.len() as u64 + 1) =>
            {
                offsets.push(pos as u64);
                entries.push(entry);
                pos += RECORD_HEADER + len;
            }
            Some(entry) => {
                return Err(raft_error(format!(
                    "{} is corrupted: entry {} at offset {} follows entry {}",
                    path.display(),
                    entry.index,
                    pos,
                    base_index + entries.len() as u64
                )));
            }
            None if is_last || torn() => return Ok((entries, offsets, LogEnd::Torn(pos))),
            None => {
                return Err(raft_error(format!(
                    "{} is corrupted at offset {}, after entry {}, and more records \
                     follow: it does not open, since dropping them could lose \
                     acknowledged entries",
                    path.display(),
                    pos,
                    base_index + entries.len() as u64
                )));
            }
        }
    }
    Ok((entries, offsets, LogEnd::Clean))
}

impl RaftStorage {
    pub fn open(dir: &Path) -> Result<(Self, HardState, RaftLog)> {
        fs::create_dir_all(dir)?;

        let state_path = dir.join("state");
        let hard_state = match fs::read(&state_path) {
            Ok(bytes) => decode_state(&state_path, &bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => HardState::default(),
            Err(e) => return Err(e.into()),
        };

        let log_path = dir.join("log");
        let bytes = match fs::read(&log_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };

        let mut log_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&log_path)?;

        // A log shorter than its header that starts like a new one: a crash
        // interrupted its creation. A compacted log is renamed into place
        // whole, so it is never cut short this way.
        let fresh = bytes.len() < LOG_HEADER && log_header(0, 0).starts_with(&bytes);
        let (base_index, base_term, entries, offsets, end) = if fresh {
            log_file.set_len(0)?;
            log_file.seek(SeekFrom::Start(0))?;
            log_file.write_all(&log_header(0, 0))?;
            log_file.sync_all()?;
            sync_dir(dir)?;
            (0, 0, Vec::new(), Vec::new(), LOG_HEADER)
        } else {
            check_header(&log_path, &bytes, LOG_MAGIC)?;
            if bytes.len() < LOG_HEADER {
                return Err(raft_error(format!(
                    "{} is corrupted: its header is cut short",
                    log_path.display()
                )));
            }
            let (base_index, base_term) = (
                read_u64(&bytes, FILE_HEADER),
                read_u64(&bytes, FILE_HEADER + 8),
            );
            if base_index == u64::MAX {
                return Err(raft_error(format!(
                    "{} is corrupted: its snapshot index is {}",
                    log_path.display(),
                    base_index
                )));
            }
            match scan(&log_path, &bytes, base_index)? {
                (entries, offsets, LogEnd::Clean) => {
                    (base_index, base_term, entries, offsets, bytes.len())
                }
                (entries, offsets, LogEnd::Torn(at)) => {
                    tracing::warn!(
                        "{}: the record at offset {} was cut short by a crash; it is \
                         dropped, {} entries kept",
                        log_path.display(),
                        at,
                        entries.len()
                    );
                    log_file.set_len(at as u64)?;
                    log_file.sync_all()?;
                    (base_index, base_term, entries, offsets, at)
                }
            }
        };

        let storage = Self {
            dir: dir.to_path_buf(),
            log_file,
            base_index,
            offsets,
            end: end as u64,
        };
        Ok((
            storage,
            hard_state,
            RaftLog::new(base_index, base_term, entries),
        ))
    }

    pub fn save_state(&self, state: &HardState) -> Result<()> {
        let body = postcard::to_stdvec(state)
            .map_err(|e| raft_error(format!("cannot encode the Raft state: {}", e)))?;
        let mut bytes = file_header(STATE_MAGIC).to_vec();
        bytes.extend_from_slice(&crc32(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        let tmp = self.dir.join("state.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, self.dir.join("state"))?;
        sync_dir(&self.dir)
    }

    pub fn append(&mut self, entries: &[LogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut buffer = Vec::new();
        let mut new_offsets = Vec::with_capacity(entries.len());
        for entry in entries {
            let body = postcard::to_stdvec(entry)
                .map_err(|e| raft_error(format!("cannot encode a Raft entry: {}", e)))?;
            let len = u32::try_from(body.len())
                .map_err(|_| raft_error(format!("Raft entry {} is too large", entry.index)))?;
            new_offsets.push(self.end + buffer.len() as u64);
            buffer.extend_from_slice(&len.to_le_bytes());
            buffer.extend_from_slice(&crc32(&body).to_le_bytes());
            buffer.extend_from_slice(&body);
        }
        self.log_file.seek(SeekFrom::Start(self.end))?;
        self.log_file.write_all(&buffer)?;
        self.log_file.sync_data()?;
        self.end += buffer.len() as u64;
        self.offsets.extend(new_offsets);
        Ok(())
    }

    pub fn truncate_from(&mut self, index: u64) -> Result<()> {
        let Some(position) = index.checked_sub(self.base_index + 1) else {
            return Ok(());
        };
        let position = position as usize;
        let Some(&offset) = self.offsets.get(position) else {
            return Ok(());
        };
        self.log_file.set_len(offset)?;
        self.log_file.sync_data()?;
        self.offsets.truncate(position);
        self.end = offset;
        Ok(())
    }

    /// Replaces the log with `entries`, which follow entry `base_index` of
    /// term `base_term`. The state machine must already hold the entries up
    /// to `base_index` durably.
    pub fn compact(&mut self, base_index: u64, base_term: u64, entries: &[LogEntry]) -> Result<()> {
        let tmp = self.dir.join("log.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&log_header(base_index, base_term))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, self.dir.join("log"))?;
        sync_dir(&self.dir)?;
        self.log_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.dir.join("log"))?;
        self.base_index = base_index;
        self.offsets.clear();
        self.end = LOG_HEADER as u64;
        self.append(entries)
    }
}

fn decode_state(path: &Path, bytes: &[u8]) -> Result<HardState> {
    check_header(path, bytes, STATE_MAGIC)?;
    let rest = &bytes[FILE_HEADER..];
    if rest.len() < 4 {
        return Err(raft_error(format!("{} is cut short", path.display())));
    }
    let mut checksum = [0u8; 4];
    checksum.copy_from_slice(&rest[..4]);
    let body = &rest[4..];
    if crc32(body) != u32::from_le_bytes(checksum) {
        return Err(raft_error(format!(
            "{} is corrupted: its checksum does not match",
            path.display()
        )));
    }
    postcard::from_bytes(body)
        .map_err(|e| raft_error(format!("{} is corrupted: {}", path.display(), e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn entry(term: u64, index: u64, data: &[u8]) -> LogEntry {
        LogEntry {
            term,
            index,
            data: data.to_vec(),
        }
    }

    fn write_three(dir: &Path) {
        let (mut storage, _, _) = RaftStorage::open(dir).unwrap();
        storage
            .append(&[entry(1, 1, b"a"), entry(1, 2, b"b"), entry(1, 3, b"c")])
            .unwrap();
    }

    #[test]
    fn reopen_restores_state_and_log() {
        let dir = tempdir().unwrap();
        {
            let (mut storage, state, entries) = RaftStorage::open(dir.path()).unwrap();
            assert_eq!(state, HardState::default());
            assert!(entries.entries().is_empty());
            storage
                .save_state(&HardState {
                    term: 3,
                    voted_for: Some("coord-2".into()),
                })
                .unwrap();
            storage
                .append(&[entry(1, 1, b"a"), entry(2, 2, b"b"), entry(3, 3, b"c")])
                .unwrap();
            storage.truncate_from(3).unwrap();
            storage.append(&[entry(3, 3, b"d")]).unwrap();
        }
        let (_, state, entries) = RaftStorage::open(dir.path()).unwrap();
        assert_eq!(state.term, 3);
        assert_eq!(state.voted_for.as_deref(), Some("coord-2"));
        assert_eq!(entries.entries().len(), 3);
        assert_eq!(entries.entries()[2].data, b"d".to_vec());
    }

    /// A crash can stop an append at any byte: every cut keeps the entries
    /// written before it, and the log takes new entries after.
    #[test]
    fn a_log_cut_at_any_byte_keeps_the_entries_before_the_cut() {
        let dir = tempdir().unwrap();
        write_three(dir.path());
        let log_path = dir.path().join("log");
        let full = fs::read(&log_path).unwrap();
        let (_, offsets, _) = scan(&log_path, &full, 0).unwrap();

        for cut in LOG_HEADER..full.len() {
            fs::write(&log_path, &full[..cut]).unwrap();
            let (mut storage, _, entries) = RaftStorage::open(dir.path()).unwrap();
            let complete = offsets
                .iter()
                .skip(1)
                .chain(std::iter::once(&(full.len() as u64)))
                .filter(|&&end| end as usize <= cut)
                .count();
            assert_eq!(entries.entries().len(), complete, "cut at {}", cut);
            let next = complete as u64 + 1;
            storage.append(&[entry(2, next, b"new")]).unwrap();
            drop(storage);
            let (_, _, entries) = RaftStorage::open(dir.path()).unwrap();
            assert_eq!(entries.entries().len(), complete + 1, "cut at {}", cut);
            assert_eq!(
                entries.entries()[complete].data,
                b"new".to_vec(),
                "cut at {}",
                cut
            );
        }
    }

    #[test]
    fn a_tail_of_zeros_is_a_torn_write() {
        let dir = tempdir().unwrap();
        write_three(dir.path());
        let log_path = dir.path().join("log");
        let mut bytes = fs::read(&log_path).unwrap();
        bytes.extend_from_slice(&[0u8; 64]);
        fs::write(&log_path, &bytes).unwrap();
        let (_, _, entries) = RaftStorage::open(dir.path()).unwrap();
        assert_eq!(entries.entries().len(), 3);
    }

    #[test]
    fn corruption_before_the_last_record_stops_the_open() {
        let dir = tempdir().unwrap();
        write_three(dir.path());
        let log_path = dir.path().join("log");
        let mut bytes = fs::read(&log_path).unwrap();
        let (_, offsets, _) = scan(&log_path, &bytes, 0).unwrap();
        // One flipped bit in the body of the second entry.
        let flip = offsets[1] as usize + RECORD_HEADER;
        bytes[flip] ^= 0x01;
        fs::write(&log_path, &bytes).unwrap();
        let error = RaftStorage::open(dir.path()).err().unwrap();
        assert!(
            error.to_string().contains("is corrupted at offset"),
            "{}",
            error
        );
        // The file is left as it was.
        assert_eq!(fs::read(&log_path).unwrap(), bytes);
    }

    #[test]
    fn a_corrupted_state_file_stops_the_open() {
        let dir = tempdir().unwrap();
        {
            let (storage, _, _) = RaftStorage::open(dir.path()).unwrap();
            storage
                .save_state(&HardState {
                    term: 7,
                    voted_for: None,
                })
                .unwrap();
        }
        let state_path = dir.path().join("state");
        let mut bytes = fs::read(&state_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&state_path, &bytes).unwrap();
        let error = RaftStorage::open(dir.path()).err().unwrap();
        assert!(error.to_string().contains("checksum"), "{}", error);
    }

    #[test]
    fn files_from_2x_are_refused_with_an_explanation() {
        let dir = tempdir().unwrap();
        // A 2.x log: records from the first byte, without a header.
        fs::write(
            dir.path().join("log"),
            [5u8, 0, 0, 0, 1, 2, 3, 4, 9, 9, 9, 9, 9],
        )
        .unwrap();
        let error = RaftStorage::open(dir.path()).err().unwrap();
        assert!(error.to_string().contains("minikv 2.x"), "{}", error);
    }

    #[test]
    fn a_compacted_log_keeps_its_base_and_the_entries_after_it() {
        let dir = tempdir().unwrap();
        write_three(dir.path());
        {
            let (mut storage, _, log) = RaftStorage::open(dir.path()).unwrap();
            storage.compact(2, 1, &log.entries()[2..]).unwrap();
            storage.append(&[entry(2, 4, b"d")]).unwrap();
            storage.truncate_from(4).unwrap();
            storage.append(&[entry(3, 4, b"e")]).unwrap();
        }
        let (_, _, log) = RaftStorage::open(dir.path()).unwrap();
        assert_eq!((log.base_index(), log.base_term()), (2, 1));
        assert_eq!(log.last_index(), 4);
        assert_eq!(log.get(3).map(|e| e.data.clone()), Some(b"c".to_vec()));
        assert_eq!(log.get(4).map(|e| e.data.clone()), Some(b"e".to_vec()));
        assert_eq!(log.get(2), None);
    }
}
