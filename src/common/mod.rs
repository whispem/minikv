pub mod storage;
pub use storage::{KVStore, MemStore, Storage};
pub mod audit;
pub mod auth;
pub mod auth_middleware;
pub mod config;
pub mod encryption;
pub mod error;
pub mod hash;
pub mod metrics;
pub mod quota;
pub mod raft;
pub mod ratelimit;
pub mod tracing_middleware;
pub mod utils;

pub mod admin_ui;
pub mod backup;
pub mod cdc;
pub mod plugin;
pub mod replication;

pub mod geo;
pub mod io_uring;
pub mod k8s_operator;
pub mod tiering;
pub mod timeseries;
pub use auth_middleware::{
    AuthExtension, AuthState, auth_middleware, get_tenant_from_request, is_admin_request,
    require_admin_middleware, require_write_middleware,
};
pub use config::{Config, CoordinatorConfig, NodeRole, RuntimeConfig, VolumeConfig, WalSyncPolicy};
pub use encryption::{
    ENCRYPTION_MANAGER, EncryptedData, EncryptionConfig, EncryptionError, EncryptionManager,
    EncryptionResult, EncryptionStatus,
};
// Deprecated since 2.0.1, still exported for compatibility.
#[allow(deprecated)]
pub use encryption::{maybe_decrypt, maybe_encrypt};
pub use error::{Error, Result};
pub use hash::{Blake3Hasher, blake3_hash, hrw_hash, select_replicas, shard_key};
// Deprecated since 2.0.1, still exported for compatibility.
#[allow(deprecated)]
pub use hash::{ConsistentHashRing, blob_prefix};
pub use metrics::{Counter, Gauge, Histogram, METRICS, MetricsRegistry};
pub use quota::{QUOTA_MANAGER, QuotaCheckResult, QuotaManager, TenantQuota, TenantUsage};
pub use ratelimit::{RateLimitConfig, RateLimitResult, RateLimitStats, RateLimiter};
pub use tracing_middleware::{
    REQUEST_ID_HEADER, generate_request_id, request_id_middleware, request_tracing_middleware,
};
pub use utils::{
    NodeState, crc32, decode_key, encode_key, format_bytes, parse_duration, timestamp_now,
};

pub use audit::{AUDIT_LOGGER, AuditEntry, AuditEventType, AuditLogger};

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
pub use k8s_operator::{MiniKVClusterSpec, MiniKVController};
