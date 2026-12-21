//! Blob storage for a volume server.
//!
//! The data directory holds numbered segment files, `seg-0000000001.dat` and
//! so on. A segment starts with [`SEGMENT_MAGIC`] and the format version
//! (u32), then holds records, appended and fsynced one by one:
//!
//! - put: tag 1 (u8), key length (u32), value length (u64), key, value,
//!   CRC32 of everything before it in the record;
//! - delete: tag 2, key length, value length 0, key, CRC32.
//!
//! The segments are the log of the volume: at startup, [`BlobStore::open`]
//! reads them in order and keeps, for each key, its last put unless a delete
//! follows. An index in memory maps each key to its record. New records go to
//! the last segment, and to a new one past [`SEGMENT_SIZE`].
//!
//! A record cut short or followed only by zeros at the end of the last
//! segment comes from an interrupted write, which was never acknowledged: it
//! is dropped. A record that cannot be read anywhere else ends the reading of
//! its segment; the store opens without the records after it, and reports
//! the damage in [`BlobStore::damage`]. The volume keeps serving; `repair`
//! copies the lost values back from other replicas.
//!
//! [`BlobStore::compact_segment`] rewrites the segments, oldest first: it copies the
//! live records of a segment to the last one, fsyncs, then removes the
//! segment. Removing the oldest segment first means that no record a removed
//! delete applied to is left behind.

use crate::common::config::MAX_VALUE_BYTES;
use crate::common::{Result, blake3_hash, crc32};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SEGMENT_MAGIC: [u8; 8] = *b"MKVSEG\0\0";
pub const FORMAT_VERSION: u32 = 1;
const SEGMENT_HEADER: u64 = 12;
/// A segment takes no new record past this size.
pub const SEGMENT_SIZE: u64 = 64 * 1024 * 1024;
const RECORD_HEADER: u64 = 1 + 4 + 8;
const CHECKSUM_LEN: u64 = 4;
const TAG_PUT: u8 = 1;
const TAG_DELETE: u8 = 2;
/// Longest key a record may hold. Keys are blob ids, under 1100 bytes.
pub const MAX_KEY_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    pub total_keys: usize,
    /// Bytes of the live values.
    pub total_bytes: u64,
    /// Bytes of the segment files.
    pub disk_bytes: u64,
    pub segments: usize,
}

/// The record of a live key.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Location {
    segment: u64,
    offset: u64,
    key_len: u64,
    value_len: u64,
}

impl Location {
    fn record_len(&self) -> u64 {
        RECORD_HEADER + self.key_len + self.value_len + CHECKSUM_LEN
    }
}

/// One live key, as [`BlobStore::inventory`] reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct InventoryEntry {
    pub key: String,
    pub size: u64,
    /// BLAKE3 of the value, or why the value could not be read.
    pub blake3: std::result::Result<String, String>,
}

/// What [`BlobStore::compact_segment`] did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CompactReport {
    pub segments_removed: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Keys whose record could not be read: dropped, so that a repair copies
    /// them back from another replica.
    pub dropped: Vec<String>,
}

/// The last segment, where records are appended.
struct Head {
    segment: u64,
    file: File,
    len: u64,
}

pub struct BlobStore {
    dir: PathBuf,
    index: HashMap<String, Location>,
    /// Length of each segment file.
    segments: std::collections::BTreeMap<u64, u64>,
    head: Head,
    /// Set after a failed write: what reached the disk is unknown, so the
    /// store takes no more writes until it is opened again.
    failed: bool,
    damage: Vec<String>,
}

fn segment_path(dir: &Path, segment: u64) -> PathBuf {
    dir.join(format!("seg-{:010}.dat", segment))
}

fn segment_number(path: &Path) -> Option<u64> {
    path.file_name()?
        .to_str()?
        .strip_prefix("seg-")?
        .strip_suffix(".dat")?
        .parse()
        .ok()
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn corrupted(message: String) -> crate::Error {
    crate::Error::Corrupted(message)
}

fn segment_header() -> [u8; SEGMENT_HEADER as usize] {
    let mut header = [0u8; SEGMENT_HEADER as usize];
    header[..8].copy_from_slice(&SEGMENT_MAGIC);
    header[8..].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header
}

/// The bytes of a record.
fn encode_record(tag: u8, key: &str, value: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(
        RECORD_HEADER as usize + key.len() + value.len() + CHECKSUM_LEN as usize,
    );
    record.push(tag);
    record.extend_from_slice(&(key.len() as u32).to_le_bytes());
    record.extend_from_slice(&(value.len() as u64).to_le_bytes());
    record.extend_from_slice(key.as_bytes());
    record.extend_from_slice(value);
    let checksum = crc32(&record);
    record.extend_from_slice(&checksum.to_le_bytes());
    record
}

/// A record read from a segment.
struct Record {
    tag: u8,
    key: String,
    value: Vec<u8>,
}

/// Why reading a record stopped.
enum ReadStop {
    /// The file ends inside the record.
    CutShort,
    /// The record is not valid.
    Unreadable(String),
    Io(std::io::Error),
}

fn read_exact(reader: &mut impl Read, buffer: &mut [u8]) -> std::result::Result<(), ReadStop> {
    reader.read_exact(buffer).map_err(|e| match e.kind() {
        ErrorKind::UnexpectedEof => ReadStop::CutShort,
        _ => ReadStop::Io(e),
    })
}

/// Reads the record at the position of `reader`, which ends at `file_len`.
fn read_record(reader: &mut impl Read, remaining: u64) -> std::result::Result<Record, ReadStop> {
    let mut header = [0u8; RECORD_HEADER as usize];
    read_exact(reader, &mut header)?;
    let tag = header[0];
    let mut word = [0u8; 4];
    word.copy_from_slice(&header[1..5]);
    let key_len = u32::from_le_bytes(word) as u64;
    let mut long = [0u8; 8];
    long.copy_from_slice(&header[5..13]);
    let value_len = u64::from_le_bytes(long);
    if tag != TAG_PUT && tag != TAG_DELETE {
        return Err(ReadStop::Unreadable(format!("unknown record tag {}", tag)));
    }
    if key_len as usize > MAX_KEY_LEN
        || value_len > MAX_VALUE_BYTES as u64
        || (tag == TAG_DELETE && value_len != 0)
    {
        return Err(ReadStop::Unreadable(format!(
            "impossible lengths: key {}, value {}",
            key_len, value_len
        )));
    }
    if RECORD_HEADER + key_len + value_len + CHECKSUM_LEN > remaining {
        return Err(ReadStop::CutShort);
    }
    let mut key = vec![0u8; key_len as usize];
    read_exact(reader, &mut key)?;
    let mut value = vec![0u8; value_len as usize];
    read_exact(reader, &mut value)?;
    let mut checksum = [0u8; 4];
    read_exact(reader, &mut checksum)?;

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&header);
    hasher.update(&key);
    hasher.update(&value);
    if hasher.finalize() != u32::from_le_bytes(checksum) {
        return Err(ReadStop::Unreadable("checksum mismatch".into()));
    }
    let key =
        String::from_utf8(key).map_err(|_| ReadStop::Unreadable("key is not UTF-8".into()))?;
    Ok(Record { tag, key, value })
}

/// Whether every byte from the position of `reader` to the end is zero: a
/// filesystem may extend a file with zeros before a write lands.
fn only_zeros(reader: &mut impl Read) -> std::io::Result<bool> {
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            return Ok(true);
        }
        if buffer[..read].iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
}

impl BlobStore {
    /// Opens the store in `dir` and rebuilds its index from the segments.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let mut numbers = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if let Some(number) = segment_number(&path) {
                numbers.push(number);
            } else if path.is_dir() || path.extension().is_some_and(|ext| ext == "blob") {
                return Err(corrupted(format!(
                    "{} holds data of minikv 2.x, which 3.0.0 does not read; read it with \
                     minikv 2.0.2",
                    dir.display()
                )));
            }
        }
        numbers.sort_unstable();

        let mut index = HashMap::new();
        let mut segments = std::collections::BTreeMap::new();
        let mut damage = Vec::new();
        let mut head = None;
        for (position, &segment) in numbers.iter().enumerate() {
            let last = position + 1 == numbers.len();
            let path = segment_path(dir, segment);
            let end = Self::load_segment(segment, &path, last, &mut index, &mut damage)?;
            segments.insert(segment, end.len);
            if last && end.clean {
                let file = OpenOptions::new().read(true).write(true).open(&path)?;
                head = Some(Head {
                    segment,
                    file,
                    len: end.len,
                });
            }
        }
        let head = match head {
            Some(head) => head,
            None => {
                let next = numbers.last().map_or(1, |n| n + 1);
                let head = Self::create_segment(dir, next)?;
                segments.insert(next, head.len);
                head
            }
        };

        Ok(Self {
            dir: dir.to_path_buf(),
            index,
            segments,
            head,
            failed: false,
            damage,
        })
    }

    /// Reads one segment into `index`. The last segment loses a torn tail;
    /// any segment stops at an unreadable record.
    fn load_segment(
        segment: u64,
        path: &Path,
        last: bool,
        index: &mut HashMap<String, Location>,
        damage: &mut Vec<String>,
    ) -> Result<SegmentEnd> {
        let mut file = OpenOptions::new().read(true).write(last).open(path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(&file);
        let mut header = [0u8; SEGMENT_HEADER as usize];
        let header_read = reader.read_exact(&mut header);
        if header_read.is_err() || header != segment_header() {
            let fresh = file_len < SEGMENT_HEADER && segment_header().starts_with(&fs::read(path)?);
            if last && fresh {
                // A crash interrupted the creation of this segment.
                drop(reader);
                file.set_len(0)?;
                file.write_all(&segment_header())?;
                file.sync_all()?;
                return Ok(SegmentEnd {
                    len: SEGMENT_HEADER,
                    clean: true,
                });
            }
            if header[..8] == SEGMENT_MAGIC {
                return Err(corrupted(format!(
                    "{} has format version {}; this minikv reads version {}",
                    path.display(),
                    u32::from_le_bytes([header[8], header[9], header[10], header[11]]),
                    FORMAT_VERSION
                )));
            }
            damage.push(format!(
                "{}: the segment header is unreadable",
                path.display()
            ));
            tracing::error!(
                "{}: the segment header is unreadable; segment ignored",
                path.display()
            );
            return Ok(SegmentEnd {
                len: file_len,
                clean: false,
            });
        }

        let mut offset = SEGMENT_HEADER;
        while offset < file_len {
            match read_record(&mut reader, file_len - offset) {
                Ok(record) => {
                    let key_len = record.key.len() as u64;
                    let value_len = record.value.len() as u64;
                    match record.tag {
                        TAG_PUT => {
                            index.insert(
                                record.key,
                                Location {
                                    segment,
                                    offset,
                                    key_len,
                                    value_len,
                                },
                            );
                        }
                        _ => {
                            index.remove(&record.key);
                        }
                    }
                    offset += RECORD_HEADER + key_len + value_len + CHECKSUM_LEN;
                }
                Err(ReadStop::Io(e)) => return Err(e.into()),
                Err(stop) => {
                    reader.seek(SeekFrom::Start(offset))?;
                    let torn = matches!(stop, ReadStop::CutShort) || only_zeros(&mut reader)?;
                    if last && torn {
                        tracing::warn!(
                            "{}: the record at offset {} was cut short by a crash; dropped",
                            path.display(),
                            offset
                        );
                        drop(reader);
                        file.set_len(offset)?;
                        file.sync_all()?;
                        return Ok(SegmentEnd {
                            len: offset,
                            clean: true,
                        });
                    }
                    let reason = match stop {
                        ReadStop::Unreadable(reason) => reason,
                        _ => "cut short".to_string(),
                    };
                    let message = format!(
                        "{}: unreadable record at offset {} ({}); the {} bytes after it are \
                         ignored",
                        path.display(),
                        offset,
                        reason,
                        file_len - offset
                    );
                    tracing::error!("{}", message);
                    damage.push(message);
                    return Ok(SegmentEnd {
                        len: file_len,
                        clean: false,
                    });
                }
            }
        }
        Ok(SegmentEnd {
            len: file_len,
            clean: true,
        })
    }

    fn create_segment(dir: &Path, segment: u64) -> Result<Head> {
        let path = segment_path(dir, segment);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(&segment_header())?;
        file.sync_all()?;
        sync_dir(dir)?;
        Ok(Head {
            segment,
            file,
            len: SEGMENT_HEADER,
        })
    }

    /// Damage found when the store opened.
    pub fn damage(&self) -> &[String] {
        &self.damage
    }

    fn check_writable(&self) -> Result<()> {
        if self.failed {
            return Err(crate::Error::Internal(format!(
                "{}: an earlier write failed; restart the volume",
                self.dir.display()
            )));
        }
        Ok(())
    }

    /// Appends `record` to the last segment, or to a new one if the last is
    /// full, and fsyncs it when `sync`. Returns where it starts.
    fn append(&mut self, record: &[u8], sync: bool) -> Result<(u64, u64)> {
        self.check_writable()?;
        if self.head.len >= SEGMENT_SIZE {
            self.roll()?;
        }
        let offset = self.head.len;
        let written = self
            .head
            .file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.head.file.write_all(record))
            .and_then(|()| {
                if sync {
                    self.head.file.sync_data()
                } else {
                    Ok(())
                }
            });
        if let Err(e) = written {
            self.failed = true;
            return Err(e.into());
        }
        self.head.len += record.len() as u64;
        self.segments.insert(self.head.segment, self.head.len);
        Ok((self.head.segment, offset))
    }

    fn sync_head(&mut self) -> Result<()> {
        if let Err(e) = self.head.file.sync_data() {
            self.failed = true;
            return Err(e.into());
        }
        Ok(())
    }

    /// Starts a new last segment.
    fn roll(&mut self) -> Result<()> {
        self.check_writable()?;
        let next = self.head.segment + 1;
        match Self::create_segment(&self.dir, next) {
            Ok(head) => {
                self.head = head;
                self.segments.insert(next, SEGMENT_HEADER);
                Ok(())
            }
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    fn check_lengths(key: &str, value: &[u8]) -> Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_BYTES {
            return Err(crate::Error::InvalidConfig(format!(
                "a key of {} bytes with a value of {} bytes is over the limits",
                key.len(),
                value.len()
            )));
        }
        Ok(())
    }

    pub fn put(&mut self, key: &str, value: &[u8]) -> Result<()> {
        Self::check_lengths(key, value)?;
        let record = encode_record(TAG_PUT, key, value);
        let (segment, offset) = self.append(&record, true)?;
        self.index.insert(
            key.to_string(),
            Location {
                segment,
                offset,
                key_len: key.len() as u64,
                value_len: value.len() as u64,
            },
        );
        Ok(())
    }

    /// Deletes `key`; nothing is written if the key does not exist.
    pub fn delete(&mut self, key: &str) -> Result<()> {
        if !self.index.contains_key(key) {
            return Ok(());
        }
        Self::check_lengths(key, &[])?;
        let record = encode_record(TAG_DELETE, key, &[]);
        self.append(&record, true)?;
        self.index.remove(key);
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.index.get(key) {
            Some(location) => self.read_value(key, location).map(Some),
            None => Ok(None),
        }
    }

    pub fn exists(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    /// The value of the record at `location`, once its checksum and key are
    /// checked.
    fn read_value(&self, key: &str, location: &Location) -> Result<Vec<u8>> {
        let path = segment_path(&self.dir, location.segment);
        let mut file = File::open(&path)?;
        file.seek(SeekFrom::Start(location.offset))?;
        let mut reader = BufReader::new(file);
        match read_record(&mut reader, location.record_len()) {
            Ok(record) if record.tag == TAG_PUT && record.key == key => Ok(record.value),
            Ok(_) => Err(corrupted(format!(
                "{} at offset {}: the record is not the put of {}",
                path.display(),
                location.offset,
                key
            ))),
            Err(ReadStop::Io(e)) => Err(e.into()),
            Err(ReadStop::CutShort) => Err(corrupted(format!(
                "{} at offset {}: the record of {} is cut short",
                path.display(),
                location.offset,
                key
            ))),
            Err(ReadStop::Unreadable(reason)) => Err(crate::Error::ChecksumMismatch {
                expected: format!("a valid record of {}", key),
                actual: format!(
                    "{} at offset {}: {}",
                    path.display(),
                    location.offset,
                    reason
                ),
            }),
        }
    }

    pub fn stats(&self) -> StoreStats {
        StoreStats {
            total_keys: self.index.len(),
            total_bytes: self.index.values().map(|l| l.value_len).sum(),
            disk_bytes: self.segments.values().sum(),
            segments: self.segments.len(),
        }
    }

    /// The live keys, sorted.
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.index.keys().cloned().collect();
        keys.sort_unstable();
        keys
    }

    /// Reads the value of `key` and returns its size and BLAKE3, or why it
    /// could not be read. `None` if the key does not exist.
    pub fn inventory(&self, key: &str) -> Option<InventoryEntry> {
        let location = self.index.get(key)?;
        Some(InventoryEntry {
            key: key.to_string(),
            size: location.value_len,
            blake3: self
                .read_value(key, location)
                .map(|value| blake3_hash(&value))
                .map_err(|e| e.to_string()),
        })
    }

    /// Ends the last segment, so that every segment that holds records
    /// becomes one that [`compact_segment`](Self::compact_segment) can
    /// rewrite. Returns those segments, oldest first.
    pub fn seal(&mut self) -> Result<Vec<u64>> {
        if self.head.len > SEGMENT_HEADER {
            self.roll()?;
        }
        let head = self.head.segment;
        Ok(self
            .segments
            .keys()
            .copied()
            .filter(|&s| s < head)
            .collect())
    }

    /// Copies the live records of `segment` to the last segment, fsyncs, and
    /// removes `segment`. `segment` must be the oldest one: a delete it holds
    /// may apply to a record of an older segment, which must be gone first.
    pub fn compact_segment(&mut self, segment: u64) -> Result<CompactReport> {
        self.check_writable()?;
        if self.segments.keys().next() != Some(&segment) || segment == self.head.segment {
            return Err(crate::Error::Internal(format!(
                "segment {} is not the oldest sealed segment",
                segment
            )));
        }
        let before = self.segments.get(&segment).copied().unwrap_or(0);
        let mut live: Vec<(String, Location)> = self
            .index
            .iter()
            .filter(|(_, location)| location.segment == segment)
            .map(|(key, location)| (key.clone(), *location))
            .collect();
        live.sort_by_key(|(_, location)| location.offset);

        let mut report = CompactReport {
            segments_removed: 1,
            bytes_before: before,
            ..CompactReport::default()
        };
        let mut moved = Vec::new();
        for (key, location) in live {
            match self.read_value(&key, &location) {
                Ok(value) => {
                    let record = encode_record(TAG_PUT, &key, &value);
                    let (to_segment, offset) = self.append(&record, false)?;
                    report.bytes_after += record.len() as u64;
                    moved.push((
                        key,
                        Location {
                            segment: to_segment,
                            offset,
                            ..location
                        },
                    ));
                }
                Err(e) => {
                    tracing::error!("Compaction of segment {} drops {}: {}", segment, key, e);
                    report.dropped.push(key);
                }
            }
        }
        // The copies may have started new segments: sync them all.
        let touched: Vec<u64> = moved.iter().map(|(_, l)| l.segment).collect();
        for touched_segment in touched {
            if touched_segment != self.head.segment {
                File::open(segment_path(&self.dir, touched_segment))?.sync_data()?;
            }
        }
        self.sync_head()?;
        for (key, location) in moved {
            self.index.insert(key, location);
        }
        for key in &report.dropped {
            self.index.remove(key);
        }
        fs::remove_file(segment_path(&self.dir, segment))?;
        sync_dir(&self.dir)?;
        self.segments.remove(&segment);
        Ok(report)
    }
}

/// Where the reading of a segment stopped.
struct SegmentEnd {
    len: u64,
    /// The whole file was read, or only a torn tail was dropped.
    clean: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn value(store: &BlobStore, key: &str) -> Option<Vec<u8>> {
        store.get(key).unwrap()
    }

    fn only_segment(dir: &Path) -> PathBuf {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| segment_number(p).is_some())
            .collect();
        files.sort();
        files.pop().unwrap()
    }

    #[test]
    fn puts_and_deletes_survive_a_reopen() {
        let dir = tempdir().unwrap();
        {
            let mut store = BlobStore::open(dir.path()).unwrap();
            store.put("a", b"1").unwrap();
            store.put("b", b"2").unwrap();
            store.put("a", b"3").unwrap();
            store.delete("b").unwrap();
            store.delete("missing").unwrap();
            store.put("empty", b"").unwrap();
        }
        let store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(value(&store, "a"), Some(b"3".to_vec()));
        assert_eq!(value(&store, "b"), None);
        assert_eq!(value(&store, "empty"), Some(Vec::new()));
        assert_eq!(store.keys(), vec!["a".to_string(), "empty".to_string()]);
        assert!(store.damage().is_empty());
    }

    #[test]
    fn a_write_cut_at_any_byte_is_dropped_and_the_rest_kept() {
        let dir = tempdir().unwrap();
        {
            let mut store = BlobStore::open(dir.path()).unwrap();
            store.put("a", b"first").unwrap();
            store.put("b", b"second").unwrap();
        }
        let path = only_segment(dir.path());
        let full = fs::read(&path).unwrap();
        let first_end = SEGMENT_HEADER as usize + encode_record(TAG_PUT, "a", b"first").len();
        for cut in first_end..full.len() {
            let copy = tempdir().unwrap();
            fs::write(copy.path().join(path.file_name().unwrap()), &full[..cut]).unwrap();
            let mut store = BlobStore::open(copy.path()).unwrap();
            assert_eq!(
                value(&store, "a"),
                Some(b"first".to_vec()),
                "cut at {}",
                cut
            );
            assert_eq!(value(&store, "b"), None, "cut at {}", cut);
            store.put("c", b"after").unwrap();
            drop(store);
            let store = BlobStore::open(copy.path()).unwrap();
            assert_eq!(
                value(&store, "c"),
                Some(b"after".to_vec()),
                "cut at {}",
                cut
            );
            assert!(store.damage().is_empty());
        }
        let mut zeros = full.clone();
        zeros.extend_from_slice(&[0; 100]);
        fs::write(&path, &zeros).unwrap();
        let store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(value(&store, "b"), Some(b"second".to_vec()));
        assert_eq!(fs::metadata(&path).unwrap().len(), full.len() as u64);
    }

    #[test]
    fn a_damaged_record_is_reported_and_reads_of_it_fail() {
        let dir = tempdir().unwrap();
        {
            let mut store = BlobStore::open(dir.path()).unwrap();
            store.put("a", b"first").unwrap();
            store.put("b", b"second").unwrap();
            store.put("c", b"third").unwrap();
        }
        let path = only_segment(dir.path());
        let mut bytes = fs::read(&path).unwrap();
        let second = SEGMENT_HEADER as usize + encode_record(TAG_PUT, "a", b"first").len() + 15;
        bytes[second] ^= 0xff;
        fs::write(&path, &bytes).unwrap();

        let mut store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(store.damage().len(), 1);
        assert_eq!(value(&store, "a"), Some(b"first".to_vec()));
        assert_eq!(value(&store, "b"), None);
        assert_eq!(value(&store, "c"), None);
        store.put("d", b"fourth").unwrap();
        assert_eq!(value(&store, "d"), Some(b"fourth".to_vec()));
        drop(store);

        // A record damaged after the store opened fails its read.
        let store = BlobStore::open(dir.path()).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let first_value = SEGMENT_HEADER as usize + RECORD_HEADER as usize + 1;
        bytes[first_value] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        assert!(store.get("a").is_err());
        let entry = store.inventory("a").unwrap();
        assert!(entry.blake3.is_err());
    }

    #[test]
    fn compaction_keeps_live_values_and_removes_old_segments() {
        let dir = tempdir().unwrap();
        let mut store = BlobStore::open(dir.path()).unwrap();
        for i in 0..20 {
            store.put(&format!("k{}", i), &[i as u8; 1000]).unwrap();
        }
        for i in 0..15 {
            store.delete(&format!("k{}", i)).unwrap();
        }
        store.put("k19", b"new").unwrap();
        let before = store.stats().disk_bytes;
        let sealed = store.seal().unwrap();
        assert_eq!(sealed.len(), 1);
        let report = store.compact_segment(sealed[0]).unwrap();
        assert!(report.dropped.is_empty());
        assert!(store.stats().disk_bytes < before / 3, "{:?}", store.stats());
        assert!(store.compact_segment(sealed[0]).is_err());
        for i in 15..19 {
            assert_eq!(value(&store, &format!("k{}", i)), Some(vec![i as u8; 1000]));
        }
        assert_eq!(value(&store, "k19"), Some(b"new".to_vec()));
        drop(store);

        let store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(store.keys().len(), 5);
        assert_eq!(value(&store, "k0"), None);
        assert_eq!(value(&store, "k19"), Some(b"new".to_vec()));
    }

    #[test]
    fn a_crash_between_the_copy_and_the_removal_loses_nothing() {
        let dir = tempdir().unwrap();
        let mut store = BlobStore::open(dir.path()).unwrap();
        store.put("kept", b"value").unwrap();
        store.put("gone", b"value").unwrap();
        store.delete("gone").unwrap();
        let sealed = store.seal().unwrap();
        let old = fs::read(segment_path(dir.path(), sealed[0])).unwrap();
        store.compact_segment(sealed[0]).unwrap();
        drop(store);
        // The old segment back: the copies come after it and win.
        fs::write(segment_path(dir.path(), sealed[0]), old).unwrap();
        let store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(value(&store, "kept"), Some(b"value".to_vec()));
        assert_eq!(value(&store, "gone"), None);
    }

    #[test]
    fn data_of_minikv_2_is_refused() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("00").join("00")).unwrap();
        let error = BlobStore::open(dir.path()).err().unwrap().to_string();
        assert!(error.contains("minikv 2.x"), "{}", error);
    }

    #[test]
    fn writes_roll_to_a_new_segment_past_the_segment_size() {
        let dir = tempdir().unwrap();
        let mut store = BlobStore::open(dir.path()).unwrap();
        let value = vec![7u8; 1 << 20];
        for i in 0..70 {
            store.put(&format!("k{}", i), &value).unwrap();
        }
        assert_eq!(store.stats().segments, 2);
        drop(store);
        let store = BlobStore::open(dir.path()).unwrap();
        assert_eq!(store.keys().len(), 70);
        assert_eq!(store.get("k69").unwrap(), Some(value));
    }
}
