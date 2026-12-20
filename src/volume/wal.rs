//! Write-ahead log of a volume.
//!
//! Each entry: `[MAGIC][SEQUENCE][OP][KEY_LEN][VALUE_LEN][KEY][VALUE][CRC32]`.
//! Every append is flushed and fsynced before it returns.
//!
//! On open, an entry cut short at the end of the file, or followed only by
//! zeros, is a write that a crash interrupted: the file is truncated before
//! it, so that new entries never follow an unreadable one. Any other
//! unreadable entry is corruption, and the WAL does not open.
//!
//! After a failed write or fsync, the file holds bytes that the WAL cannot
//! account for: the WAL refuses every later append, until it is opened again.

use crate::common::config::MAX_VALUE_BYTES;
use crate::common::{Error, Result, crc32};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const WAL_MAGIC: [u8; 4] = [0x57, 0x41, 0x4C, 0x31]; // "WAL1"
const OP_PUT: u8 = 1;
const OP_DELETE: u8 = 2;
/// Magic, sequence, op, key length and value length.
const ENTRY_HEADER: u64 = 4 + 8 + 1 + 4 + 4;
const CHECKSUM_LEN: u64 = 4;
/// Longest key accepted when reading: a longer length is corruption.
const MAX_KEY_LEN: usize = 64 * 1024;

/// Represents a single operation in the log, either a write (Put) or a delete.
#[derive(Debug, Clone)]
pub struct WalEntry {
    pub sequence: u64,
    pub op: WalOp,
}

#[derive(Debug, Clone)]
pub enum WalOp {
    Put { key: String, value: Vec<u8> },
    Delete { key: String },
}

pub struct Wal {
    path: PathBuf,
    writer: BufWriter<File>,
    next_sequence: u64,
    failed: bool,
}

/// Why reading an entry stopped.
enum ReadStop {
    /// The file ended inside the entry.
    CutShort,
    /// The entry is complete but unreadable; it ends at this offset.
    Unreadable(u64, String),
    Io(std::io::Error),
}

impl Wal {
    /// Opens the WAL, drops a tail that a crash cut short, and continues the
    /// sequence after the last entry.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let created = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        if created && let Some(parent) = path.parent() {
            File::open(parent)?.sync_all()?;
        }

        let (valid_len, next_sequence) = Self::check(&path, &file)?;
        let length = file.metadata()?.len();
        if valid_len < length {
            tracing::warn!(
                "{}: the entry at offset {} was cut short by a crash; the WAL is \
                 truncated there",
                path.display(),
                valid_len
            );
            file.set_len(valid_len)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::Start(valid_len))?;

        Ok(Self {
            path,
            writer: BufWriter::new(file),
            next_sequence,
            failed: false,
        })
    }

    /// The length of the readable entries at the start of the file, and the
    /// sequence that follows them. Fails on corruption.
    fn check(path: &Path, file: &File) -> Result<(u64, u64)> {
        let length = file.metadata()?.len();
        let mut reader = BufReader::new(file.try_clone()?);
        let mut offset = 0u64;
        let mut next_sequence = 0u64;
        while offset < length {
            match Self::read_entry(&mut reader, offset) {
                Ok((entry, end)) => {
                    next_sequence = next_sequence.max(entry.sequence.saturating_add(1));
                    offset = end;
                }
                Err(ReadStop::CutShort) => return Ok((offset, next_sequence)),
                Err(ReadStop::Unreadable(end, reason)) => {
                    if end >= length || Self::zeros_from(file, offset, length)? {
                        return Ok((offset, next_sequence));
                    }
                    return Err(Error::Wal(format!(
                        "{} is corrupted at offset {} ({}), and more entries follow: \
                         it does not open, since dropping them could lose acknowledged \
                         writes",
                        path.display(),
                        offset,
                        reason
                    )));
                }
                Err(ReadStop::Io(e)) => return Err(e.into()),
            }
        }
        Ok((offset, next_sequence))
    }

    /// Whether the bytes of `file` from `offset` to `length` are all zeros,
    /// as a file system can leave after a crash.
    fn zeros_from(file: &File, offset: u64, length: u64) -> Result<bool> {
        let mut reader = BufReader::new(file.try_clone()?);
        reader.seek(SeekFrom::Start(offset))?;
        let mut buffer = [0u8; 8192];
        let mut left = length - offset;
        while left > 0 {
            let n = reader.read(&mut buffer[..left.min(8192) as usize])?;
            if n == 0 {
                break;
            }
            if buffer[..n].iter().any(|&b| b != 0) {
                return Ok(false);
            }
            left -= n as u64;
        }
        Ok(true)
    }

    pub fn append_put(&mut self, key: &str, value: &[u8]) -> Result<u64> {
        self.append(OP_PUT, key, Some(value))
    }

    pub fn append_delete(&mut self, key: &str) -> Result<u64> {
        self.append(OP_DELETE, key, None)
    }

    fn append(&mut self, op: u8, key: &str, value: Option<&[u8]>) -> Result<u64> {
        if self.failed {
            return Err(Error::Wal(format!(
                "{}: an earlier write failed; the volume must be restarted",
                self.path.display()
            )));
        }
        // The bounds of read_entry: an entry it would refuse must not be
        // written. Checked before writing, so that a refusal does not fail the
        // WAL.
        if key.len() > MAX_KEY_LEN {
            return Err(Error::Wal(format!(
                "key of {} bytes is too long",
                key.len()
            )));
        }
        let val_len = value.map_or(0, <[u8]>::len);
        if val_len > MAX_VALUE_BYTES {
            return Err(Error::Wal(format!(
                "value of {} bytes is too large",
                val_len
            )));
        }
        let sequence = self.next_sequence;
        let Some(next_sequence) = sequence.checked_add(1) else {
            return Err(Error::Wal(format!(
                "{}: no sequence number left",
                self.path.display()
            )));
        };
        let result = self.write_entry(sequence, op, key, value).and_then(|()| {
            self.writer.flush()?;
            self.writer.get_ref().sync_all()?;
            Ok(())
        });
        if let Err(e) = result {
            self.failed = true;
            return Err(e);
        }
        self.next_sequence = next_sequence;
        Ok(sequence)
    }

    fn write_entry(
        &mut self,
        sequence: u64,
        op: u8,
        key: &str,
        value: Option<&[u8]>,
    ) -> Result<()> {
        let key_bytes = key.as_bytes();
        let val_bytes = value.unwrap_or(&[]);
        // Both fit: append checked them against MAX_KEY_LEN and MAX_VALUE_BYTES.
        let key_len = key_bytes.len() as u32;
        let val_len = val_bytes.len() as u32;

        let mut entry =
            Vec::with_capacity(ENTRY_HEADER as usize + key_bytes.len() + val_bytes.len() + 4);
        entry.extend_from_slice(&WAL_MAGIC);
        entry.extend_from_slice(&sequence.to_le_bytes());
        entry.push(op);
        entry.extend_from_slice(&key_len.to_le_bytes());
        entry.extend_from_slice(&val_len.to_le_bytes());
        entry.extend_from_slice(key_bytes);
        if op == OP_PUT {
            entry.extend_from_slice(val_bytes);
        }
        let checksum = crc32(&entry[WAL_MAGIC.len()..]);
        entry.extend_from_slice(&checksum.to_le_bytes());
        self.writer.write_all(&entry)?;
        Ok(())
    }

    /// Calls `callback` on each entry of the WAL at `path`, which
    /// [`Wal::open`] has checked.
    pub fn replay<F>(path: impl AsRef<Path>, mut callback: F) -> Result<()>
    where
        F: FnMut(WalEntry) -> Result<()>,
    {
        let path = path.as_ref();
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let length = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        let mut offset = 0u64;
        while offset < length {
            match Self::read_entry(&mut reader, offset) {
                Ok((entry, end)) => {
                    callback(entry)?;
                    offset = end;
                }
                Err(ReadStop::Io(e)) => return Err(e.into()),
                Err(ReadStop::CutShort) | Err(ReadStop::Unreadable(..)) => {
                    return Err(Error::Wal(format!(
                        "{}: unreadable entry at offset {}",
                        path.display(),
                        offset
                    )));
                }
            }
        }
        Ok(())
    }

    /// Reads the entry that starts at `offset`, and returns it with the
    /// offset where it ends.
    fn read_entry<R: Read>(
        reader: &mut R,
        offset: u64,
    ) -> std::result::Result<(WalEntry, u64), ReadStop> {
        let read = |reader: &mut R, buffer: &mut [u8]| match reader.read_exact(buffer) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Err(ReadStop::CutShort),
            Err(e) => Err(ReadStop::Io(e)),
        };
        let mut header = [0u8; ENTRY_HEADER as usize];
        read(reader, &mut header)?;
        let unreadable_header =
            |reason: &str| ReadStop::Unreadable(offset + ENTRY_HEADER, reason.to_string());
        if header[..4] != WAL_MAGIC {
            return Err(unreadable_header("bad magic"));
        }
        let mut sequence = [0u8; 8];
        sequence.copy_from_slice(&header[4..12]);
        let sequence = u64::from_le_bytes(sequence);
        let op = header[12];
        let mut key_len = [0u8; 4];
        key_len.copy_from_slice(&header[13..17]);
        let key_len = u32::from_le_bytes(key_len) as usize;
        let mut val_len = [0u8; 4];
        val_len.copy_from_slice(&header[17..21]);
        let val_len = u32::from_le_bytes(val_len) as usize;
        if op != OP_PUT && op != OP_DELETE {
            return Err(unreadable_header("unknown operation"));
        }
        if key_len > MAX_KEY_LEN || val_len > MAX_VALUE_BYTES {
            return Err(unreadable_header("impossible length"));
        }
        let body_len = key_len + if op == OP_PUT { val_len } else { 0 };
        let end = offset + ENTRY_HEADER + body_len as u64 + CHECKSUM_LEN;

        let mut body = vec![0u8; body_len];
        read(reader, &mut body)?;
        let mut checksum = [0u8; 4];
        read(reader, &mut checksum)?;

        let mut covered = header[4..].to_vec();
        covered.extend_from_slice(&body);
        if crc32(&covered) != u32::from_le_bytes(checksum) {
            return Err(ReadStop::Unreadable(end, "checksum mismatch".into()));
        }
        let value = body.split_off(key_len);
        let key = String::from_utf8(body)
            .map_err(|_| ReadStop::Unreadable(end, "key is not UTF-8".into()))?;
        let op = if op == OP_PUT {
            WalOp::Put { key, value }
        } else {
            WalOp::Delete { key }
        };
        Ok((WalEntry { sequence, op }, end))
    }

    /// Empties the WAL.
    pub fn truncate(&mut self) -> Result<()> {
        self.writer.flush()?;
        let file = self.writer.get_ref();
        file.set_len(0)?;
        file.sync_all()?;
        self.writer.get_mut().seek(SeekFrom::Start(0))?;
        self.next_sequence = 0;
        self.failed = false;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_wal_basic() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");

        {
            let mut wal = Wal::open(&wal_path).unwrap();

            let seq1 = wal.append_put("key1", b"value1").unwrap();
            let seq2 = wal.append_put("key2", b"value2").unwrap();
            let seq3 = wal.append_delete("key1").unwrap();

            assert_eq!(seq1, 0);
            assert_eq!(seq2, 1);
            assert_eq!(seq3, 2);

            wal.sync().unwrap();
        }

        let mut entries = Vec::new();
        Wal::replay(&wal_path, |entry| {
            entries.push(entry);
            Ok(())
        })
        .unwrap();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].sequence, 0);
        assert_eq!(entries[1].sequence, 1);
        assert_eq!(entries[2].sequence, 2);

        match &entries[0].op {
            WalOp::Put { key, value } => {
                assert_eq!(key, "key1");
                assert_eq!(value, b"value1");
            }
            _ => panic!("Expected Put"),
        }
    }

    #[test]
    fn test_wal_reopen() {
        let dir = tempdir().unwrap();
        let wal_path = dir.path().join("reopen.wal");

        {
            let mut wal = Wal::open(&wal_path).unwrap();
            wal.append_put("key1", b"value1").unwrap();
            wal.append_put("key2", b"value2").unwrap();
            wal.sync().unwrap();
        }

        {
            let mut wal = Wal::open(&wal_path).unwrap();
            assert_eq!(wal.next_sequence, 2);
            let seq = wal.append_put("key3", b"value3").unwrap();
            assert_eq!(seq, 2);
            wal.sync().unwrap();
        }

        let mut count = 0;
        Wal::replay(&wal_path, |_| {
            count += 1;
            Ok(())
        })
        .unwrap();

        assert_eq!(count, 3);
    }

    fn three_entries(path: &Path) -> Vec<u8> {
        let mut wal = Wal::open(path).unwrap();
        wal.append_put("a", b"one").unwrap();
        wal.append_delete("a").unwrap();
        wal.append_put("b", b"two").unwrap();
        drop(wal);
        std::fs::read(path).unwrap()
    }

    fn replayed(path: &Path) -> Vec<u64> {
        let mut sequences = Vec::new();
        Wal::replay(path, |entry| {
            sequences.push(entry.sequence);
            Ok(())
        })
        .unwrap();
        sequences
    }

    /// A crash can stop an append at any byte: every cut keeps the entries
    /// before it, and new entries follow them, never the cut one.
    #[test]
    fn a_wal_cut_at_any_byte_keeps_the_entries_before_the_cut() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let full = three_entries(&path);
        let ends = {
            let mut ends = Vec::new();
            let mut reader = std::io::Cursor::new(&full);
            let mut offset = 0;
            while let Ok((_, end)) = Wal::read_entry(&mut reader, offset) {
                ends.push(end);
                offset = end;
            }
            ends
        };
        for cut in 0..full.len() {
            std::fs::write(&path, &full[..cut]).unwrap();
            let complete = ends.iter().filter(|&&end| end as usize <= cut).count();
            let mut wal = Wal::open(&path).unwrap();
            assert_eq!(wal.next_sequence, complete as u64, "cut at {}", cut);
            wal.append_put("c", b"new").unwrap();
            drop(wal);
            let expected: Vec<u64> = (0..=complete as u64).collect();
            assert_eq!(replayed(&path), expected, "cut at {}", cut);
        }
    }

    #[test]
    fn a_tail_of_zeros_is_a_torn_write() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = three_entries(&path);
        bytes.extend_from_slice(&[0u8; 100]);
        std::fs::write(&path, &bytes).unwrap();
        let wal = Wal::open(&path).unwrap();
        assert_eq!(wal.next_sequence, 3);
        assert_eq!(replayed(&path), vec![0, 1, 2]);
    }

    #[test]
    fn corruption_before_the_last_entry_stops_the_open() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut bytes = three_entries(&path);
        // One flipped bit in the key of the first entry.
        bytes[ENTRY_HEADER as usize] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        let error = Wal::open(&path).err().unwrap();
        assert!(
            error.to_string().contains("is corrupted at offset 0"),
            "{}",
            error
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn a_key_too_long_to_read_back_is_refused_without_failing_the_wal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut wal = Wal::open(&path).unwrap();
        assert!(wal.append_put(&"k".repeat(MAX_KEY_LEN + 1), b"v").is_err());
        wal.append_put("k", b"v").unwrap();
        drop(wal);
        assert_eq!(replayed(&path), vec![0]);
    }

    #[test]
    fn an_entry_with_the_last_sequence_number_does_not_panic() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut wal = Wal::open(&path).unwrap();
        wal.write_entry(u64::MAX, OP_PUT, "k", Some(b"v")).unwrap();
        wal.sync().unwrap();
        drop(wal);

        let mut wal = Wal::open(&path).unwrap();
        assert!(wal.append_put("k", b"w").is_err());
        assert_eq!(replayed(&path), vec![u64::MAX]);
    }
}
