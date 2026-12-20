//! The `minikv` binary: `minikv coordinator` and `minikv volume` start the
//! nodes of a cluster, and `minikv put`, `get` and `delete` talk to a
//! coordinator over HTTP.
//!
//! Every option can also come from the `MINIKV_*` environment variable named
//! after it: `--peers` from `MINIKV_PEERS`, `--heartbeat-ms` from
//! `MINIKV_HEARTBEAT_MS`. An option given on the command line wins.

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use minikv::Coordinator;
use minikv::common::CoordinatorConfig;
use minikv::common::config::{
    DEFAULT_COORDINATOR_DB_PATH, DEFAULT_COORDINATOR_GRPC_ADDR, DEFAULT_COORDINATOR_HTTP_ADDR,
    DEFAULT_COORDINATOR_URL, DEFAULT_REPLICAS,
};
use minikv::volume::server::{VolumeServer, VolumeServerConfig};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "minikv")]
#[command(about = "minikv distributed key-value and object store")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a coordinator: Raft, metadata, and the HTTP and S3 API
    Coordinator(CoordinatorArgs),

    /// Run a volume server, which stores the values
    Volume(VolumeArgs),

    /// Store the content of a file under a key
    Put {
        key: String,

        #[arg(long)]
        file: PathBuf,

        #[command(flatten)]
        client: ClientArgs,
    },

    /// Read a key, into a file or to standard output
    Get {
        key: String,

        /// File to write the value to. Without it, the value goes to standard output.
        #[arg(long)]
        output: Option<PathBuf>,

        #[command(flatten)]
        client: ClientArgs,
    },

    /// Delete a key
    Delete {
        key: String,

        #[command(flatten)]
        client: ClientArgs,
    },
}

#[derive(Args)]
struct CoordinatorArgs {
    /// Node id, unique in the cluster.
    #[arg(long, env = "MINIKV_ID")]
    id: String,

    /// HTTP API address.
    #[arg(long, env = "MINIKV_BIND", default_value = DEFAULT_COORDINATOR_HTTP_ADDR)]
    bind: SocketAddr,

    /// gRPC address, between the nodes.
    #[arg(long, env = "MINIKV_GRPC", default_value = DEFAULT_COORDINATOR_GRPC_ADDR)]
    grpc: SocketAddr,

    /// Directory of the metadata and the Raft log.
    #[arg(long, env = "MINIKV_DB", default_value = DEFAULT_COORDINATOR_DB_PATH)]
    db: PathBuf,

    /// gRPC addresses of the other coordinators, separated by commas.
    #[arg(long, env = "MINIKV_PEERS", value_delimiter = ',')]
    peers: Vec<String>,

    /// Number of volumes that store each value.
    #[arg(long, env = "MINIKV_REPLICAS", default_value_t = DEFAULT_REPLICAS)]
    replicas: usize,
}

#[derive(Args)]
struct VolumeArgs {
    /// Node id, unique in the cluster.
    #[arg(long, env = "MINIKV_ID")]
    id: String,

    /// HTTP address.
    #[arg(long, env = "MINIKV_BIND", default_value = "0.0.0.0:6000")]
    bind: SocketAddr,

    /// gRPC address, which the coordinators call.
    #[arg(long, env = "MINIKV_GRPC", default_value = "0.0.0.0:6001")]
    grpc: SocketAddr,

    /// Directory of the segment files.
    #[arg(long, env = "MINIKV_DATA", default_value = "./vol-data")]
    data: PathBuf,

    /// Directory of the write-ahead log.
    #[arg(long, env = "MINIKV_WAL", default_value = "./vol-wal")]
    wal: PathBuf,

    /// HTTP addresses of the coordinators, separated by commas.
    #[arg(
        long,
        env = "MINIKV_COORDINATORS",
        value_delimiter = ',',
        required = true
    )]
    coordinators: Vec<String>,

    /// gRPC address that the coordinators use to reach this volume, when it
    /// differs from --grpc.
    #[arg(long, env = "MINIKV_ADVERTISE")]
    advertise: Option<String>,

    /// Interval between the heartbeats sent to the coordinators.
    #[arg(long, env = "MINIKV_HEARTBEAT_MS", default_value = "1000")]
    heartbeat_ms: u64,
}

#[derive(Args)]
struct ClientArgs {
    /// HTTP address of a coordinator.
    #[arg(long, env = "MINIKV_COORDINATOR", default_value = DEFAULT_COORDINATOR_URL)]
    coordinator: String,
}

impl ClientArgs {
    fn base(&self) -> String {
        self.coordinator.trim_end_matches('/').to_string()
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: cannot start the async runtime: {}", error);
            return ExitCode::FAILURE;
        }
    };
    let result = match cli.command {
        Command::Coordinator(args) => {
            init_node_logs();
            runtime.block_on(run_coordinator(args))
        }
        Command::Volume(args) => {
            init_node_logs();
            runtime.block_on(run_volume(args))
        }
        Command::Put { key, file, client } => {
            init_client_logs();
            runtime.block_on(put(&client.base(), &key, &file))
        }
        Command::Get {
            key,
            output,
            client,
        } => {
            init_client_logs();
            runtime.block_on(get(&client.base(), &key, output.as_deref()))
        }
        Command::Delete { key, client } => {
            init_client_logs();
            runtime.block_on(delete(&client.base(), &key))
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {:#}", error);
            ExitCode::FAILURE
        }
    }
}

fn init_node_logs() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
}

/// The client writes values to standard output, so its logs go to standard
/// error, and only when `RUST_LOG` asks for them.
fn init_client_logs() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
}

async fn run_coordinator(args: CoordinatorArgs) -> anyhow::Result<()> {
    let config = CoordinatorConfig {
        bind_addr: args.bind,
        grpc_addr: args.grpc,
        db_path: args.db,
        peers: args
            .peers
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        replicas: args.replicas,
        ..Default::default()
    };
    Coordinator::new(config, args.id).serve().await?;
    Ok(())
}

async fn run_volume(args: VolumeArgs) -> anyhow::Result<()> {
    let config = VolumeServerConfig {
        volume_id: args.id,
        http_addr: args.bind,
        grpc_addr: args.grpc,
        advertise_grpc: advertised_address(args.grpc, args.advertise),
        data_path: args.data,
        wal_path: args.wal,
        coordinators: args
            .coordinators
            .into_iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect(),
        heartbeat_interval: Duration::from_millis(args.heartbeat_ms.max(50)),
    };
    VolumeServer::open(config)?.serve().await?;
    Ok(())
}

fn advertised_address(grpc: SocketAddr, advertise: Option<String>) -> String {
    match advertise {
        Some(addr) if addr.starts_with("http://") || addr.starts_with("https://") => addr,
        Some(addr) => format!("http://{}", addr),
        None if grpc.ip().is_unspecified() => format!("http://127.0.0.1:{}", grpc.port()),
        None => format!("http://{}", grpc),
    }
}

async fn put(coordinator: &str, key: &str, file: &Path) -> anyhow::Result<()> {
    let value = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    let response = reqwest::Client::new()
        .post(format!("{}/{}", coordinator, key))
        .body(value)
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("PUT {} failed: {}: {}", key, status, body.trim());
    }
    println!("PUT {}: {}", key, status);
    Ok(())
}

async fn get(coordinator: &str, key: &str, output: Option<&Path>) -> anyhow::Result<()> {
    let response = reqwest::get(format!("{}/{}", coordinator, key))
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("GET {} failed: {}: {}", key, status, body.trim());
    }
    let value = response
        .bytes()
        .await
        .with_context(|| format!("cannot read the value of {}", key))?;
    match output {
        Some(path) => {
            std::fs::write(path, &value)
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!(
                "GET {}: {} bytes written to {}",
                key,
                value.len(),
                path.display()
            );
        }
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&value)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

async fn delete(coordinator: &str, key: &str) -> anyhow::Result<()> {
    let response = reqwest::Client::new()
        .delete(format!("{}/{}", coordinator, key))
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("DELETE {} failed: {}: {}", key, status, body.trim());
    }
    println!("DELETE {}: {}", key, status);
    Ok(())
}
