//! Settings of a coordinator, and the defaults of the `minikv` command line.
//!
//! minikv reads no configuration file: each node takes its settings from the
//! options of `minikv coordinator` or `minikv volume`, or from the matching
//! `MINIKV_*` environment variables.

use crate::common::{NodeTls, Token};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Default HTTP API address of a coordinator.
pub const DEFAULT_COORDINATOR_HTTP_ADDR: &str = "0.0.0.0:8000";

/// Default gRPC address of a coordinator.
pub const DEFAULT_COORDINATOR_GRPC_ADDR: &str = "0.0.0.0:8001";

/// Default directory of the metadata and the Raft log of a coordinator.
pub const DEFAULT_COORDINATOR_DB_PATH: &str = "./coord-data";

/// Default number of volumes that store each value.
pub const DEFAULT_REPLICAS: usize = 3;

/// Coordinator that `minikv put`, `get` and `delete` talk to by default: the
/// default HTTP address of a coordinator, on this machine.
pub const DEFAULT_COORDINATOR_URL: &str = "https://localhost:8000";

/// Largest value that minikv stores, and the default of `--max-value-bytes`.
pub const MAX_VALUE_BYTES: usize = 64 * 1024 * 1024;

/// Largest gRPC message between the nodes: a value, its key and the fields
/// around them.
pub const MAX_GRPC_MESSAGE_BYTES: usize = MAX_VALUE_BYTES + 1024 * 1024;

const ELECTION_TIMEOUT_MS: u64 = 300;
const HEARTBEAT_INTERVAL_MS: u64 = 50;

/// Settings of a coordinator.
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    /// HTTP API, over TLS.
    pub bind_addr: SocketAddr,

    /// gRPC between the nodes, over mutual TLS.
    pub grpc_addr: SocketAddr,

    /// Metadata and Raft log.
    pub db_path: PathBuf,

    /// gRPC addresses of the other coordinators.
    pub peers: Vec<String>,

    /// Number of volumes that store each value.
    pub replicas: usize,

    /// Raft election timeout, in milliseconds.
    pub election_timeout_ms: u64,

    /// Interval between the heartbeats of the Raft leader, in milliseconds.
    pub heartbeat_interval_ms: u64,

    /// Certificate, key and CA of the node.
    pub tls: NodeTls,

    /// Carried by every HTTP request but the health checks.
    pub token: Token,

    /// Largest value accepted, at most [`MAX_VALUE_BYTES`].
    pub max_value_bytes: usize,
}

impl CoordinatorConfig {
    /// The defaults of the `minikv coordinator` options, with `tls` and
    /// `token`.
    pub fn new(tls: NodeTls, token: Token) -> Self {
        Self {
            // The constants are valid socket addresses.
            bind_addr: DEFAULT_COORDINATOR_HTTP_ADDR.parse().unwrap(),
            grpc_addr: DEFAULT_COORDINATOR_GRPC_ADDR.parse().unwrap(),
            db_path: PathBuf::from(DEFAULT_COORDINATOR_DB_PATH),
            peers: vec![],
            replicas: DEFAULT_REPLICAS,
            election_timeout_ms: ELECTION_TIMEOUT_MS,
            heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
            tls,
            token,
            max_value_bytes: MAX_VALUE_BYTES,
        }
    }
}

/// When a volume syncs its WAL to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WalSyncPolicy {
    /// Flushes and fsyncs the WAL after every write.
    #[default]
    Always,
    /// Flushes the WAL to the operating system after every write, without
    /// fsync: a machine crash can lose the last writes. Despite the name,
    /// nothing runs periodically.
    Interval,
    /// Leaves each write in the WAL's memory buffer until the buffer fills or
    /// the WAL is flushed: a crash of the process can lose the last writes.
    Never,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_coordinator_url_reaches_the_default_coordinator_address() {
        let address: SocketAddr = DEFAULT_COORDINATOR_HTTP_ADDR.parse().unwrap();
        let url = reqwest::Url::parse(DEFAULT_COORDINATOR_URL).unwrap();
        assert_eq!(url.port(), Some(address.port()));
    }
}
