pub mod storage;
pub use storage::{KVStore, MemStore, Storage};
pub mod config;
pub mod error;
pub mod hash;
pub mod metrics;
pub mod raft;
pub mod tracing_middleware;
pub mod utils;

pub mod admin_ui;
pub mod backup;
pub mod cdc;
pub mod plugin;
pub mod replication;

pub mod geo;
pub mod io_uring;
pub mod tiering;
pub use config::{Config, CoordinatorConfig, NodeRole, RuntimeConfig, VolumeConfig, WalSyncPolicy};
pub use error::{Error, Result};
pub use hash::{Blake3Hasher, blake3_hash, hrw_hash, select_replicas, shard_key};
// Deprecated since 2.0.1, still exported for compatibility.
#[allow(deprecated)]
pub use hash::{ConsistentHashRing, blob_prefix};
pub use metrics::{Counter, Gauge, Histogram, METRICS, MetricsRegistry};
pub use tracing_middleware::{
    REQUEST_ID_HEADER, generate_request_id, request_id_middleware, request_tracing_middleware,
};
pub use utils::{
    NodeState, crc32, decode_key, encode_key, format_bytes, parse_duration, timestamp_now,
};

pub use admin_ui::{DashboardStats, admin_dashboard, create_admin_ui_router};
pub use backup::{
    BACKUP_MANAGER, BackupConfig, BackupDestination, BackupManager, BackupManifest, BackupProgress,
    BackupStatus, BackupType, RestoreConfig, init_backup,
};
pub use cdc::{
    CDC_MANAGER, CDCConfig, CDCEvent, CDCManager, CDCMetadata, CDCOperation, SinkConfig, init_cdc,
};
pub use plugin::{
    PLUGIN_MANAGER, Plugin, PluginConfig, PluginInfo, PluginManager, PluginState, PluginType,
    PluginVersion, get_plugin_manager,
};
pub use replication::{
    ConflictResolution, REPLICATION_MANAGER, ReplicationConfig, ReplicationEvent,
    ReplicationEventType, ReplicationManager, ReplicationStatus, VectorClock,
    get_replication_manager, init_replication,
};

pub use geo::{GeoConfig, GeoLocation, GeoRouter, RegionConfig, RoutingStrategy};
pub use io_uring::{IoUring, IoUringConfig, IoUringStats};
