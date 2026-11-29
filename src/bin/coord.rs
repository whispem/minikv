//! The `minikv-coord` binary.
//!
//! `serve` takes `bind_addr`, `grpc_addr`, `db_path`, `peers` and `replicas`
//! from, in this order of priority: its flags, the `MINIKV_COORDINATOR__*`
//! environment variables, `config.local.toml`, `config.toml` (see
//! [`minikv::common::Config::load`]), and the defaults. It does not apply the
//! other settings of the `[coordinator]` section, and logs a warning for each
//! one that differs from its default. It stops with an error when a source
//! holds a value that is not valid.

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, parser::ValueSource};
use minikv::common::config::{
    DEFAULT_COORDINATOR_DB_PATH, DEFAULT_COORDINATOR_GRPC_ADDR, DEFAULT_COORDINATOR_HTTP_ADDR,
    DEFAULT_REPLICAS,
};
use minikv::{Coordinator, common::CoordinatorConfig};
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser)]
#[command(name = "minikv-coord")]
#[command(about = "minikv coordinator with Raft consensus")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Serve {
        #[arg(long)]
        id: String,

        /// HTTP API address.
        #[arg(long, default_value = DEFAULT_COORDINATOR_HTTP_ADDR)]
        bind: SocketAddr,

        /// gRPC address, between the nodes.
        #[arg(long, default_value = DEFAULT_COORDINATOR_GRPC_ADDR)]
        grpc: SocketAddr,

        /// Directory of the metadata, Raft log, vector index and audit log.
        #[arg(long, default_value = DEFAULT_COORDINATOR_DB_PATH)]
        db: PathBuf,

        /// gRPC addresses of the other coordinators, separated by commas.
        #[arg(long, value_delimiter = ',')]
        peers: Vec<String>,

        /// Number of volumes that store each value.
        #[arg(long, default_value_t = DEFAULT_REPLICAS)]
        replicas: usize,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;

    match cli.command {
        Commands::Serve {
            id,
            bind,
            grpc,
            db,
            peers,
            replicas,
        } => {
            let serve = matches.subcommand_matches("serve");
            let given = |flag: &str| {
                serve.and_then(|m| m.value_source(flag)) == Some(ValueSource::CommandLine)
            };

            let section = minikv::common::config::Config::try_load_coordinator()
                .map_err(|e| anyhow::anyhow!("invalid configuration: {}", e))?;
            let mut coord_config = match section {
                Some(section) => {
                    warn_about_ignored_settings(&section);
                    CoordinatorConfig {
                        bind_addr: section.bind_addr,
                        grpc_addr: section.grpc_addr,
                        db_path: section.db_path,
                        peers: section.peers,
                        replicas: section.replicas,
                        ..Default::default()
                    }
                }
                None => CoordinatorConfig::default(),
            };
            if given("bind") {
                coord_config.bind_addr = bind;
            }
            if given("grpc") {
                coord_config.grpc_addr = grpc;
            }
            if given("db") {
                coord_config.db_path = db;
            }
            if given("peers") {
                coord_config.peers = peers;
            }
            if given("replicas") {
                coord_config.replicas = replicas;
            }

            let coord = Coordinator::new(coord_config, id);
            coord.serve().await?;
        }
    }

    Ok(())
}

/// Logs a warning for each setting of the file's `[coordinator]` section that
/// `serve` does not apply, when it differs from the value in use.
fn warn_about_ignored_settings(file: &CoordinatorConfig) {
    let default = CoordinatorConfig::default();
    let mut ignored = Vec::new();
    if file.election_timeout_ms != default.election_timeout_ms {
        ignored.push(format!(
            "election_timeout_ms = {} (the coordinator uses {})",
            file.election_timeout_ms, default.election_timeout_ms
        ));
    }
    if file.heartbeat_interval_ms != default.heartbeat_interval_ms {
        ignored.push(format!(
            "heartbeat_interval_ms = {} (the coordinator uses {})",
            file.heartbeat_interval_ms, default.heartbeat_interval_ms
        ));
    }
    if file.snapshot_threshold != default.snapshot_threshold {
        ignored.push(format!(
            "snapshot_threshold = {} (reserved: there are no Raft snapshots)",
            file.snapshot_threshold
        ));
    }
    if file.num_shards != default.num_shards {
        ignored.push(format!(
            "num_shards = {} (reserved: placement uses no shards)",
            file.num_shards
        ));
    }
    if file.tls_cert_path.is_some() || file.tls_key_path.is_some() {
        ignored.push("tls_cert_path and tls_key_path (TLS stays off)".to_string());
    }
    for setting in ignored {
        tracing::warn!("[coordinator] {} is not applied by minikv-coord", setting);
    }
}
