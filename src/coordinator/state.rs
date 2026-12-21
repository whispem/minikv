use crate::common::Result;
use crate::coordinator::metadata::{KeyChange, KeyMetadata, MetadataStore};
use crate::coordinator::raft_node::{Snapshot, StateMachine};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Command {
    PutKey(KeyMetadata),
    DeleteKey(String),
    /// Moves the copies of a key, as long as its blob is still `blob_id`:
    /// a repair must not undo a write that happened meanwhile.
    SetReplicas {
        key: String,
        blob_id: String,
        replicas: Vec<String>,
        updated_at: u64,
    },
}

impl Command {
    pub fn encode(&self) -> Result<Vec<u8>> {
        postcard::to_stdvec(self)
            .map_err(|e| crate::Error::Internal(format!("cannot encode command: {}", e)))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        postcard::from_bytes(bytes)
            .map_err(|e| crate::Error::Internal(format!("cannot decode command: {}", e)))
    }
}

/// Applies committed entry `index` of term `term` to the metadata store. An
/// error stops the Raft node: skipping the entry would leave this
/// coordinator's metadata different from the others'.
pub fn apply(store: &MetadataStore, index: u64, term: u64, data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return store.apply(KeyChange::Nothing, index, term);
    }
    match Command::decode(data)? {
        Command::PutKey(meta) => store.apply(KeyChange::Put(&meta), index, term),
        Command::DeleteKey(key) => store.apply(KeyChange::Delete(&key), index, term),
        Command::SetReplicas {
            key,
            blob_id,
            replicas,
            updated_at,
        } => match store.get_key(&key)? {
            Some(meta) if meta.blob_id == blob_id => {
                let meta = KeyMetadata {
                    replicas,
                    updated_at,
                    ..meta
                };
                store.apply(KeyChange::Put(&meta), index, term)
            }
            _ => store.apply(KeyChange::Nothing, index, term),
        },
    }
}

/// The metadata store, as the state machine of the Raft log.
pub struct MetadataMachine(pub Arc<MetadataStore>);

impl StateMachine for MetadataMachine {
    fn apply(&self, index: u64, term: u64, data: &[u8]) -> Result<()> {
        apply(&self.0, index, term, data)
    }

    fn applied(&self) -> Result<(u64, u64)> {
        self.0.applied()
    }

    fn sync(&self) -> Result<()> {
        self.0.sync()
    }

    fn snapshot(&self) -> Result<Snapshot> {
        let (index, term, data) = self.0.snapshot()?;
        Ok(Snapshot { index, term, data })
    }

    fn install(&self, snapshot: &Snapshot) -> Result<()> {
        self.0
            .install(snapshot.index, snapshot.term, &snapshot.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::metadata::KeyState;
    use tempfile::tempdir;

    #[test]
    fn commands_update_the_metadata_store() {
        let dir = tempdir().unwrap();
        let store = MetadataStore::open(dir.path().join("meta")).unwrap();
        let meta = KeyMetadata {
            key: "photos/cat.png".to_string(),
            blob_id: "photos/cat.png#1".to_string(),
            replicas: vec!["vol-1".to_string(), "vol-2".to_string()],
            size: 3,
            blake3: "abc".to_string(),
            created_at: 1,
            updated_at: 1,
            state: KeyState::Active,
        };
        apply(&store, 1, 1, &Command::PutKey(meta).encode().unwrap()).unwrap();
        let stored = store.get_key("photos/cat.png").unwrap().unwrap();
        assert_eq!(stored.replicas.len(), 2);

        apply(&store, 2, 2, &[]).unwrap();
        assert!(store.get_key("photos/cat.png").unwrap().is_some());

        let move_to = |blob_id: &str| {
            Command::SetReplicas {
                key: "photos/cat.png".into(),
                blob_id: blob_id.into(),
                replicas: vec!["vol-9".into()],
                updated_at: 9,
            }
            .encode()
            .unwrap()
        };
        apply(&store, 3, 2, &move_to("photos/cat.png#0")).unwrap();
        let unchanged = store.get_key("photos/cat.png").unwrap().unwrap();
        assert_eq!(unchanged.replicas.len(), 2);
        apply(&store, 4, 2, &move_to("photos/cat.png#1")).unwrap();
        let moved = store.get_key("photos/cat.png").unwrap().unwrap();
        assert_eq!(
            (moved.replicas, moved.updated_at),
            (vec!["vol-9".to_string()], 9)
        );

        apply(
            &store,
            5,
            2,
            &Command::DeleteKey("photos/cat.png".to_string())
                .encode()
                .unwrap(),
        )
        .unwrap();
        apply(&store, 6, 2, &move_to("photos/cat.png#1")).unwrap();
        assert!(store.get_key("photos/cat.png").unwrap().is_none());
        assert!(apply(&store, 7, 2, b"not a command").is_err());
        assert_eq!(store.applied().unwrap(), (6, 2));
    }
}
