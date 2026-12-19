pub mod config;
pub mod error;
pub mod hash;
pub mod metrics;
pub mod raft;
pub mod utils;

pub use config::{Config, CoordinatorConfig, NodeRole, RuntimeConfig, VolumeConfig, WalSyncPolicy};
pub use error::{Error, Result};
pub use hash::{Blake3Hasher, blake3_hash, hrw_hash, select_replicas, shard_key};
// Deprecated since 2.0.1, still exported for compatibility.
#[allow(deprecated)]
pub use hash::{ConsistentHashRing, blob_prefix};
pub use metrics::{Counter, Gauge, Histogram, METRICS, MetricsRegistry};
pub use utils::{
    NodeState, crc32, decode_key, encode_key, format_bytes, parse_duration, timestamp_now,
};
