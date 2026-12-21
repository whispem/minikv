//! The file written by `minikv backup` and read by `minikv restore`.
//!
//! The file starts with [`MAGIC`] and the format version (u32). Each key
//! follows as a record: tag 1 (u8), key length (u32), value length (u64),
//! the key, the value. A final record closes the file: tag 0, the number of
//! keys (u64), and the BLAKE3 hash of every byte before the hash. A file cut
//! short, altered or with bytes after the end does not restore.

use crate::common::config::MAX_VALUE_BYTES;
use crate::common::{MAX_KEY_BYTES, Result};
use std::io::{ErrorKind, Read, Write};

pub const MAGIC: [u8; 8] = *b"MKVBKUP\0";
pub const VERSION: u32 = 1;

const TAG_END: u8 = 0;
const TAG_KEY: u8 = 1;

fn error(message: String) -> crate::Error {
    crate::Error::Internal(message)
}

/// Writes a backup file: [`BackupWriter::add`] for each key, then
/// [`BackupWriter::finish`].
pub struct BackupWriter<W: Write> {
    out: W,
    hasher: blake3::Hasher,
    count: u64,
}

impl<W: Write> BackupWriter<W> {
    pub fn new(out: W) -> Result<Self> {
        let mut writer = Self {
            out,
            hasher: blake3::Hasher::new(),
            count: 0,
        };
        writer.write(&MAGIC)?;
        writer.write(&VERSION.to_le_bytes())?;
        Ok(writer)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.hasher.update(bytes);
        self.out.write_all(bytes)?;
        Ok(())
    }

    pub fn add(&mut self, key: &str, value: &[u8]) -> Result<()> {
        if key.len() > MAX_KEY_BYTES || value.len() > MAX_VALUE_BYTES {
            return Err(error(format!(
                "{} is over the limits of a key or a value",
                key
            )));
        }
        self.write(&[TAG_KEY])?;
        self.write(&(key.len() as u32).to_le_bytes())?;
        self.write(&(value.len() as u64).to_le_bytes())?;
        self.write(key.as_bytes())?;
        self.write(value)?;
        self.count += 1;
        Ok(())
    }

    /// Writes the final record and returns the output and the number of keys.
    pub fn finish(mut self) -> Result<(W, u64)> {
        self.write(&[TAG_END])?;
        let count = self.count;
        self.write(&count.to_le_bytes())?;
        let hash = self.hasher.finalize();
        self.out.write_all(hash.as_bytes())?;
        self.out.flush()?;
        Ok((self.out, count))
    }
}

/// Reads a backup file, one key at a time. The hash is checked at the end:
/// read the whole file once before acting on its keys.
pub struct BackupReader<R: Read> {
    input: R,
    hasher: blake3::Hasher,
    count: u64,
    done: bool,
}

impl<R: Read> BackupReader<R> {
    pub fn new(input: R) -> Result<Self> {
        let mut reader = Self {
            input,
            hasher: blake3::Hasher::new(),
            count: 0,
            done: false,
        };
        let mut header = [0u8; 12];
        reader.read(&mut header)?;
        if header[..8] != MAGIC {
            return Err(error("this is not a minikv backup file".into()));
        }
        let mut version = [0u8; 4];
        version.copy_from_slice(&header[8..]);
        let version = u32::from_le_bytes(version);
        if version != VERSION {
            return Err(error(format!(
                "backup format version {}; this minikv reads version {}",
                version, VERSION
            )));
        }
        Ok(reader)
    }

    fn read(&mut self, buffer: &mut [u8]) -> Result<()> {
        self.input.read_exact(buffer).map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEof => error("the backup file is cut short".into()),
            _ => e.into(),
        })?;
        self.hasher.update(buffer);
        Ok(())
    }

    fn read_u32(&mut self) -> Result<u32> {
        let mut word = [0u8; 4];
        self.read(&mut word)?;
        Ok(u32::from_le_bytes(word))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let mut word = [0u8; 8];
        self.read(&mut word)?;
        Ok(u64::from_le_bytes(word))
    }

    /// The next key and its value, or `None` after the final record, once
    /// the count and the hash match.
    pub fn next_key(&mut self) -> Result<Option<(String, Vec<u8>)>> {
        if self.done {
            return Ok(None);
        }
        let mut tag = [0u8; 1];
        self.read(&mut tag)?;
        match tag[0] {
            TAG_KEY => {
                let key_len = self.read_u32()? as usize;
                let value_len = self.read_u64()?;
                if key_len > MAX_KEY_BYTES || value_len > MAX_VALUE_BYTES as u64 {
                    return Err(error(format!(
                        "the backup file is corrupted: a key of {} bytes with a value of {} bytes",
                        key_len, value_len
                    )));
                }
                let mut key = vec![0u8; key_len];
                self.read(&mut key)?;
                let key = String::from_utf8(key).map_err(|_| {
                    error("the backup file is corrupted: a key is not UTF-8".into())
                })?;
                let mut value = vec![0u8; value_len as usize];
                self.read(&mut value)?;
                self.count += 1;
                Ok(Some((key, value)))
            }
            TAG_END => {
                let count = self.read_u64()?;
                let expected = self.hasher.finalize();
                let mut hash = [0u8; 32];
                self.input
                    .read_exact(&mut hash)
                    .map_err(|e| match e.kind() {
                        ErrorKind::UnexpectedEof => error("the backup file is cut short".into()),
                        _ => e.into(),
                    })?;
                if count != self.count || hash != *expected.as_bytes() {
                    return Err(error(
                        "the backup file is corrupted: its hash does not match".into(),
                    ));
                }
                let mut rest = [0u8; 1];
                if self.input.read(&mut rest)? != 0 {
                    return Err(error("the backup file has bytes after its end".into()));
                }
                self.done = true;
                Ok(None)
            }
            other => Err(error(format!(
                "the backup file is corrupted: unknown record {}",
                other
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup(keys: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = BackupWriter::new(Vec::new()).unwrap();
        for (key, value) in keys {
            writer.add(key, value).unwrap();
        }
        writer.finish().unwrap().0
    }

    fn read_all(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
        let mut reader = BackupReader::new(bytes)?;
        let mut keys = Vec::new();
        while let Some(key) = reader.next_key()? {
            keys.push(key);
        }
        Ok(keys)
    }

    #[test]
    fn keys_read_back_as_written() {
        let bytes = backup(&[("a", b"1"), ("photos/cat.png", b""), ("b", &[7; 1000])]);
        let keys = read_all(&bytes).unwrap();
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[1], ("photos/cat.png".to_string(), Vec::new()));
        assert_eq!(keys[2].1, vec![7; 1000]);
        assert!(read_all(&backup(&[])).unwrap().is_empty());
    }

    #[test]
    fn a_cut_or_changed_byte_is_refused() {
        let bytes = backup(&[("a", b"1"), ("b", b"22")]);
        for cut in 0..bytes.len() {
            assert!(read_all(&bytes[..cut]).is_err(), "cut at {}", cut);
        }
        for at in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert!(read_all(&changed).is_err(), "byte {} changed", at);
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(read_all(&longer).is_err());
    }
}
