//! Coordinator metadata, stored in RocksDB.
//!
//! The store holds the key metadata (replicas, size, BLAKE3 hash, timestamps)
//! and the volume registry (addresses, state and the counters of the last
//! heartbeat). Values are encoded with postcard, which is positional: a field
//! cannot be removed without making the existing data unreadable. The
//! `config` column family records the format version: a store written by
//! minikv 2.x, with bincode, does not open.
//!
//! The keys come from the Raft log: each change is written in one batch with
//! the index and term of its entry (`applied` in `config`), so that a
//! restart resumes after the last entry applied, and a snapshot of the keys
//! says which entry it reflects. The volume registry is local to each
//! coordinator, filled by heartbeats, and is not in snapshots.

use crate::common::{NodeState, Result};
use rocksdb::{DB, Options, WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};
use std::path::Path;

const CF_KEYS: &str = "keys";
const CF_VOLUMES: &str = "volumes";
const CF_CONFIG: &str = "config";
const FORMAT_KEY: &str = "format";
const APPLIED_KEY: &str = "applied";
const FORMAT_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyMetadata {
    pub key: String,
    pub blob_id: String,
    pub replicas: Vec<String>,
    pub size: u64,
    pub blake3: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub state: KeyState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyState {
    Active,
    Tombstone,
}

/// A volume server known to the coordinator: its addresses, its state and the
/// counters of its last heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeMetadata {
    pub volume_id: String,
    pub address: String,
    pub grpc_address: String,
    pub state: NodeState,
    pub total_keys: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub last_heartbeat: u64,
}

pub struct MetadataStore {
    db: DB,
}

/// A change of the keys, from one Raft entry.
pub enum KeyChange<'a> {
    Put(&'a KeyMetadata),
    Delete(&'a str),
    /// An entry that changes no key, such as the first entry of a leader.
    Nothing,
}

/// The keys at one Raft entry.
#[derive(Debug, Serialize, Deserialize)]
struct SnapshotBody {
    /// Each key with its metadata, encoded as in the store.
    keys: Vec<(Vec<u8>, Vec<u8>)>,
}

impl MetadataStore {
    #[allow(clippy::result_large_err)]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let existed = path.join("CURRENT").exists();
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);

        let db = DB::open_cf(&opts, path, vec![CF_KEYS, CF_VOLUMES, CF_CONFIG])?;
        let store = Self { db };
        match store.get_config(FORMAT_KEY)? {
            Some(version) if version == FORMAT_VERSION.to_le_bytes() => {}
            Some(version) => {
                return Err(crate::Error::MetadataCorrupted(format!(
                    "{} has format version {:?}; this minikv reads version {}",
                    path.display(),
                    version,
                    FORMAT_VERSION
                )));
            }
            None if existed && !store.is_empty()? => {
                return Err(crate::Error::MetadataCorrupted(format!(
                    "{} was written by minikv 2.x, with bincode, which 3.0.0 does not \
                     read; start this coordinator with an empty directory, or read it \
                     with minikv 2.0.2",
                    path.display()
                )));
            }
            None => store.put_config(FORMAT_KEY, &FORMAT_VERSION.to_le_bytes())?,
        }
        Ok(store)
    }

    fn cf(&self, name: &str) -> Result<&rocksdb::ColumnFamily> {
        self.db
            .cf_handle(name)
            .ok_or_else(|| crate::Error::MetadataCorrupted(format!("no column family {}", name)))
    }

    fn is_empty(&self) -> Result<bool> {
        for name in [CF_KEYS, CF_VOLUMES] {
            let mut iter = self
                .db
                .iterator_cf(self.cf(name)?, rocksdb::IteratorMode::Start);
            if iter.next().is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[allow(clippy::result_large_err)]
    pub fn put_key(&self, meta: &KeyMetadata) -> Result<()> {
        self.db
            .put_cf(self.cf(CF_KEYS)?, meta.key.as_bytes(), encode(meta)?)?;
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    pub fn get_key(&self, key: &str) -> Result<Option<KeyMetadata>> {
        match self.db.get_cf(self.cf(CF_KEYS)?, key.as_bytes())? {
            Some(bytes) => Ok(Some(decode(&bytes)?)),
            None => Ok(None),
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn delete_key(&self, key: &str) -> Result<()> {
        self.db.delete_cf(self.cf(CF_KEYS)?, key.as_bytes())?;
        Ok(())
    }

    pub fn list_keys(&self) -> Result<Vec<String>> {
        let iter = self
            .db
            .iterator_cf(self.cf(CF_KEYS)?, rocksdb::IteratorMode::Start);
        let mut keys = Vec::new();
        for item in iter {
            let (key_bytes, _) = item?;
            let key = String::from_utf8(key_bytes.to_vec())
                .map_err(|_| crate::Error::MetadataCorrupted("Invalid UTF-8".into()))?;
            keys.push(key);
        }
        Ok(keys)
    }

    /// The metadata of every key.
    pub fn list_key_metadata(&self) -> Result<Vec<KeyMetadata>> {
        let mut metas = Vec::new();
        for item in self
            .db
            .iterator_cf(self.cf(CF_KEYS)?, rocksdb::IteratorMode::Start)
        {
            let (_, value) = item?;
            metas.push(decode(&value)?);
        }
        Ok(metas)
    }

    /// Applies `change`, from Raft entry `index` of term `term`.
    pub fn apply(&self, change: KeyChange<'_>, index: u64, term: u64) -> Result<()> {
        let mut batch = WriteBatch::default();
        match change {
            KeyChange::Put(meta) => {
                batch.put_cf(self.cf(CF_KEYS)?, meta.key.as_bytes(), encode(meta)?)
            }
            KeyChange::Delete(key) => batch.delete_cf(self.cf(CF_KEYS)?, key.as_bytes()),
            KeyChange::Nothing => {}
        }
        batch.put_cf(self.cf(CF_CONFIG)?, APPLIED_KEY, encode(&(index, term))?);
        self.db.write(batch)?;
        Ok(())
    }

    /// The index and term of the last Raft entry applied, `(0, 0)` if none.
    pub fn applied(&self) -> Result<(u64, u64)> {
        match self.get_config(APPLIED_KEY)? {
            Some(bytes) => decode(&bytes),
            None => Ok((0, 0)),
        }
    }

    /// Makes every change applied so far durable. RocksDB writes are not
    /// fsynced one by one: before the Raft log drops entries, the changes
    /// they made must be on disk.
    pub fn sync(&self) -> Result<()> {
        self.db.flush_wal(true)?;
        Ok(())
    }

    /// The keys, read at one point, with the index and term of the last Raft
    /// entry applied to them.
    pub fn snapshot(&self) -> Result<(u64, u64, Vec<u8>)> {
        let snapshot = self.db.snapshot();
        let (index, term) = match snapshot.get_cf(self.cf(CF_CONFIG)?, APPLIED_KEY)? {
            Some(bytes) => decode(&bytes)?,
            None => (0, 0),
        };
        let mut keys = Vec::new();
        for item in snapshot.iterator_cf(self.cf(CF_KEYS)?, rocksdb::IteratorMode::Start) {
            let (key, value) = item?;
            keys.push((key.to_vec(), value.to_vec()));
        }
        Ok((index, term, encode(&SnapshotBody { keys })?))
    }

    /// Replaces every key with those of a snapshot of entry `index`, in one
    /// fsynced batch: after a crash, the store holds either the old keys or
    /// the new ones.
    pub fn install(&self, index: u64, term: u64, data: &[u8]) -> Result<()> {
        let body: SnapshotBody = decode(data)?;
        let keys = self.cf(CF_KEYS)?;
        let mut batch = WriteBatch::default();
        for item in self.db.iterator_cf(keys, rocksdb::IteratorMode::Start) {
            let (key, _) = item?;
            batch.delete_cf(keys, key);
        }
        for (key, value) in &body.keys {
            decode::<KeyMetadata>(value)?;
            batch.put_cf(keys, key, value);
        }
        batch.put_cf(self.cf(CF_CONFIG)?, APPLIED_KEY, encode(&(index, term))?);
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.db.write_opt(batch, &options)?;
        Ok(())
    }

    pub fn put_volume(&self, meta: &VolumeMetadata) -> Result<()> {
        self.db.put_cf(
            self.cf(CF_VOLUMES)?,
            meta.volume_id.as_bytes(),
            encode(meta)?,
        )?;
        Ok(())
    }

    pub fn get_volume(&self, volume_id: &str) -> Result<Option<VolumeMetadata>> {
        match self.db.get_cf(self.cf(CF_VOLUMES)?, volume_id.as_bytes())? {
            Some(bytes) => Ok(Some(decode(&bytes)?)),
            None => Ok(None),
        }
    }

    pub fn list_volumes(&self) -> Result<Vec<VolumeMetadata>> {
        let iter = self
            .db
            .iterator_cf(self.cf(CF_VOLUMES)?, rocksdb::IteratorMode::Start);
        let mut volumes = Vec::new();
        for item in iter {
            let (_, value_bytes) = item?;
            volumes.push(decode(&value_bytes)?);
        }
        Ok(volumes)
    }

    pub fn get_healthy_volumes(&self) -> Result<Vec<VolumeMetadata>> {
        Ok(self
            .list_volumes()?
            .into_iter()
            .filter(|v| v.state.is_healthy())
            .collect())
    }

    pub fn put_config(&self, key: &str, value: &[u8]) -> Result<()> {
        self.db.put_cf(self.cf(CF_CONFIG)?, key.as_bytes(), value)?;
        Ok(())
    }

    pub fn get_config(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.db.get_cf(self.cf(CF_CONFIG)?, key.as_bytes())?)
    }

    pub fn flush(&self) -> Result<()> {
        self.db.flush()?;
        Ok(())
    }
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_stdvec(value)
        .map_err(|e| crate::Error::Internal(format!("cannot encode metadata: {}", e)))
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    postcard::from_bytes(bytes).map_err(|e| crate::Error::MetadataCorrupted(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_metadata_store() {
        let dir = tempdir().unwrap();
        let store = MetadataStore::open(dir.path().join("test.db")).unwrap();

        let meta = KeyMetadata {
            key: "test-key".to_string(),
            blob_id: "test-key#1".to_string(),
            replicas: vec!["vol-1".to_string(), "vol-2".to_string()],
            size: 1024,
            blake3: "abc123".to_string(),
            created_at: 1234567890,
            updated_at: 1234567890,
            state: KeyState::Active,
        };
        store.put_key(&meta).unwrap();

        let retrieved = store.get_key("test-key").unwrap().unwrap();
        assert_eq!(retrieved.key, "test-key");
        assert_eq!(retrieved.replicas.len(), 2);

        store.delete_key("test-key").unwrap();
        assert!(store.get_key("test-key").unwrap().is_none());
    }

    #[test]
    fn test_volume_registry() {
        let dir = tempdir().unwrap();
        let store = MetadataStore::open(dir.path().join("test.db")).unwrap();

        let vol = VolumeMetadata {
            volume_id: "vol-1".to_string(),
            address: "http://localhost:6000".to_string(),
            grpc_address: "http://localhost:6001".to_string(),
            state: NodeState::Alive,
            total_keys: 100,
            total_bytes: 1024000,
            free_bytes: 5000000,
            last_heartbeat: 1234567890,
        };

        store.put_volume(&vol).unwrap();

        let retrieved = store.get_volume("vol-1").unwrap().unwrap();
        assert_eq!(retrieved.volume_id, "vol-1");

        let volumes = store.list_volumes().unwrap();
        assert_eq!(volumes.len(), 1);
    }

    #[test]
    fn a_store_without_the_format_version_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("meta");
        {
            let store = MetadataStore::open(&path).unwrap();
            store
                .put_key(&KeyMetadata {
                    key: "k".into(),
                    blob_id: "k#1".into(),
                    replicas: vec![],
                    size: 0,
                    blake3: String::new(),
                    created_at: 0,
                    updated_at: 0,
                    state: KeyState::Active,
                })
                .unwrap();
            // What a 2.x store looks like: data, and no format version.
            store
                .db
                .delete_cf(store.cf(CF_CONFIG).unwrap(), FORMAT_KEY)
                .unwrap();
        }
        let error = MetadataStore::open(&path).err().unwrap();
        assert!(error.to_string().contains("minikv 2.x"), "{}", error);
    }

    fn key(name: &str) -> KeyMetadata {
        KeyMetadata {
            key: name.into(),
            blob_id: format!("{}#1", name),
            replicas: vec!["vol-1".into()],
            size: 1,
            blake3: String::new(),
            created_at: 0,
            updated_at: 0,
            state: KeyState::Active,
        }
    }

    #[test]
    fn a_snapshot_replaces_the_keys_and_the_applied_entry() {
        let dir = tempdir().unwrap();
        let source = MetadataStore::open(dir.path().join("source")).unwrap();
        source.apply(KeyChange::Put(&key("a")), 1, 1).unwrap();
        source.apply(KeyChange::Put(&key("b")), 2, 1).unwrap();
        source.apply(KeyChange::Delete("a"), 3, 2).unwrap();
        source.apply(KeyChange::Nothing, 4, 3).unwrap();
        assert_eq!(source.applied().unwrap(), (4, 3));
        let (index, term, data) = source.snapshot().unwrap();
        assert_eq!((index, term), (4, 3));

        let target = MetadataStore::open(dir.path().join("target")).unwrap();
        target.apply(KeyChange::Put(&key("old")), 1, 1).unwrap();
        target.install(index, term, &data).unwrap();
        assert_eq!(target.list_keys().unwrap(), vec!["b".to_string()]);
        assert_eq!(target.applied().unwrap(), (4, 3));
        assert!(target.install(5, 3, b"not a snapshot").is_err());
        assert_eq!(target.list_keys().unwrap(), vec!["b".to_string()]);
    }
}
