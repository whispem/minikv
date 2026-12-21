//! The `minikv` binary: `minikv coordinator` and `minikv volume` start the
//! nodes of a cluster, `minikv put`, `get` and `delete` talk to a coordinator
//! over HTTPS, and `minikv certs` creates the certificates of a cluster.
//!
//! Every option can also come from the `MINIKV_*` environment variable named
//! after it: `--peers` from `MINIKV_PEERS`, `--heartbeat-ms` from
//! `MINIKV_HEARTBEAT_MS`. An option given on the command line wins.

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use minikv::Coordinator;
use minikv::common::config::{
    DEFAULT_COORDINATOR_DB_PATH, DEFAULT_COORDINATOR_GRPC_ADDR, DEFAULT_COORDINATOR_HTTP_ADDR,
    DEFAULT_COORDINATOR_URL, DEFAULT_REPLICAS, MAX_VALUE_BYTES,
};
use minikv::common::{CoordinatorConfig, NodeTls, Token};
use minikv::coordinator::raft_node::SNAPSHOT_EVERY;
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

    /// Save every key and its value to a file
    Backup {
        /// File to write. It is replaced only once the backup is complete.
        #[arg(long)]
        out: PathBuf,

        #[command(flatten)]
        client: ClientArgs,
    },

    /// Write every key of a backup file to the cluster, after checking the
    /// whole file
    Restore {
        file: PathBuf,

        #[command(flatten)]
        client: ClientArgs,
    },

    /// Create a certificate authority, then a certificate for each node
    Certs(CertsArgs),
}

/// What every node needs: TLS between the nodes and towards the clients, and
/// the token of the HTTP API.
#[derive(Args)]
struct SecurityArgs {
    /// PEM certificate of this node, signed by the CA.
    #[arg(long, env = "MINIKV_TLS_CERT")]
    tls_cert: PathBuf,

    /// PEM private key of this node.
    #[arg(long, env = "MINIKV_TLS_KEY")]
    tls_key: PathBuf,

    /// PEM certificate of the cluster CA.
    #[arg(long, env = "MINIKV_TLS_CA")]
    tls_ca: PathBuf,

    /// Token of the HTTP API, at least 16 characters. Prefer MINIKV_TOKEN:
    /// other users of the machine can read the command line.
    #[arg(long, env = "MINIKV_TOKEN", hide_env_values = true)]
    token: String,
}

impl SecurityArgs {
    fn load(&self) -> anyhow::Result<(NodeTls, Token)> {
        let tls = NodeTls::load(&self.tls_cert, &self.tls_key, &self.tls_ca)?;
        let token = Token::new(self.token.clone())?;
        Ok((tls, token))
    }
}

#[derive(Args)]
struct CertsArgs {
    /// Directory of the files: ca.pem and ca-key.pem, then NAME.pem and
    /// NAME-key.pem for each node. An existing CA in it signs the new
    /// certificates.
    #[arg(long, default_value = "./certs")]
    out: PathBuf,

    /// Names of the nodes: the host names or IP addresses that the other
    /// nodes and the clients use to reach them. Each certificate is also
    /// valid for localhost, 127.0.0.1 and ::1.
    #[arg(required = true)]
    names: Vec<String>,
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

    /// Largest value accepted, in bytes: a larger one gets 413. At most 64 MiB.
    #[arg(long, env = "MINIKV_MAX_VALUE_BYTES", default_value_t = MAX_VALUE_BYTES as u64,
          value_parser = clap::value_parser!(u64).range(1..=MAX_VALUE_BYTES as u64))]
    max_value_bytes: u64,

    /// Applied Raft entries after which the Raft log is compacted into a
    /// snapshot of the metadata.
    #[arg(long, env = "MINIKV_SNAPSHOT_EVERY", default_value_t = SNAPSHOT_EVERY,
          value_parser = clap::value_parser!(u64).range(1..))]
    snapshot_every: u64,

    #[command(flatten)]
    security: SecurityArgs,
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

    /// HTTPS addresses of the coordinators (https://host:port or
    /// host:port), separated by commas.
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

    #[command(flatten)]
    security: SecurityArgs,
}

#[derive(Args)]
struct ClientArgs {
    /// HTTPS address of a coordinator.
    #[arg(long, env = "MINIKV_COORDINATOR", default_value = DEFAULT_COORDINATOR_URL)]
    coordinator: String,

    /// PEM certificate of the cluster CA.
    #[arg(long, env = "MINIKV_TLS_CA")]
    tls_ca: PathBuf,

    /// Token of the HTTP API. Prefer MINIKV_TOKEN: other users of the machine
    /// can read the command line.
    #[arg(long, env = "MINIKV_TOKEN", hide_env_values = true)]
    token: String,
}

/// A coordinator, and how to reach it.
struct Client {
    base: String,
    http: reqwest::Client,
    authorization: String,
}

impl Client {
    /// The URL of `key`, with the characters that a path cannot hold
    /// encoded; a `/` in the key becomes `%2F`.
    fn key_url(&self, key: &str) -> anyhow::Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.base)
            .with_context(|| format!("{} is not a URL", self.base))?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("{} cannot take a path", self.base))?
            .pop_if_empty()
            .push(key);
        Ok(url)
    }
}

impl ClientArgs {
    fn connect(&self) -> anyhow::Result<Client> {
        let ca = minikv::common::tls::read_pem(&self.tls_ca, "CA certificate")?;
        Ok(Client {
            base: https_url(&self.coordinator)?,
            http: minikv::common::tls::https_client(&ca, CLIENT_TIMEOUT)?,
            authorization: Token::new(self.token.clone())?.header_value(),
        })
    }
}

/// Longer than the request timeout of a coordinator, which answers 503 first.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(40);

/// `https://host:port` from `host:port` or an `https` URL, without a final
/// slash. An `http` URL is refused: every node serves HTTPS only.
fn https_url(address: &str) -> anyhow::Result<String> {
    let address = address.trim().trim_end_matches('/');
    if address.starts_with("http://") {
        bail!("{} uses http: minikv serves HTTPS only", address);
    }
    Ok(match address.strip_prefix("https://") {
        Some(_) => address.to_string(),
        None => format!("https://{}", address),
    })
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
            client
                .connect()
                .and_then(|client| runtime.block_on(put(&client, &key, &file)))
        }
        Command::Get {
            key,
            output,
            client,
        } => {
            init_client_logs();
            client
                .connect()
                .and_then(|client| runtime.block_on(get(&client, &key, output.as_deref())))
        }
        Command::Delete { key, client } => {
            init_client_logs();
            client
                .connect()
                .and_then(|client| runtime.block_on(delete(&client, &key)))
        }
        Command::Backup { out, client } => {
            init_client_logs();
            client
                .connect()
                .and_then(|client| runtime.block_on(backup(&client, &out)))
        }
        Command::Restore { file, client } => {
            init_client_logs();
            client
                .connect()
                .and_then(|client| runtime.block_on(restore(&client, &file)))
        }
        Command::Certs(args) => certs(&args),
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
    let (tls, token) = args.security.load()?;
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
        // Bounded by MAX_VALUE_BYTES, which fits in usize.
        max_value_bytes: args.max_value_bytes as usize,
        snapshot_every: args.snapshot_every,
        ..CoordinatorConfig::new(tls, token)
    };
    Coordinator::new(config, args.id).serve().await?;
    Ok(())
}

async fn run_volume(args: VolumeArgs) -> anyhow::Result<()> {
    let (tls, token) = args.security.load()?;
    let coordinators = args
        .coordinators
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .map(https_url)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let config = VolumeServerConfig {
        volume_id: args.id,
        http_addr: args.bind,
        grpc_addr: args.grpc,
        advertise_grpc: advertised_address(args.grpc, args.advertise),
        data_path: args.data,
        wal_path: args.wal,
        coordinators,
        heartbeat_interval: Duration::from_millis(args.heartbeat_ms.max(50)),
        tls,
        token,
    };
    VolumeServer::open(config)?.serve().await?;
    Ok(())
}

fn advertised_address(grpc: SocketAddr, advertise: Option<String>) -> String {
    match advertise {
        Some(addr) if addr.starts_with("https://") => addr,
        Some(addr) => format!("https://{}", addr.trim_start_matches("http://")),
        None if grpc.ip().is_unspecified() => format!("https://127.0.0.1:{}", grpc.port()),
        None => format!("https://{}", grpc),
    }
}

async fn put(client: &Client, key: &str, file: &Path) -> anyhow::Result<()> {
    let value = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    let response = client
        .http
        .post(client.key_url(key)?)
        .header("authorization", &client.authorization)
        .body(value)
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", client.base))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("PUT {} failed: {}: {}", key, status, body.trim());
    }
    println!("PUT {}: {}", key, status);
    Ok(())
}

async fn get(client: &Client, key: &str, output: Option<&Path>) -> anyhow::Result<()> {
    let response = client
        .http
        .get(client.key_url(key)?)
        .header("authorization", &client.authorization)
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", client.base))?;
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

async fn delete(client: &Client, key: &str) -> anyhow::Result<()> {
    let response = client
        .http
        .delete(client.key_url(key)?)
        .header("authorization", &client.authorization)
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", client.base))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("DELETE {} failed: {}: {}", key, status, body.trim());
    }
    println!("DELETE {}: {}", key, status);
    Ok(())
}

/// Lists the keys, then reads each one into the backup file. A key deleted
/// meanwhile is left out; a key written meanwhile is saved as it is when it
/// is read.
async fn backup(client: &Client, out: &Path) -> anyhow::Result<()> {
    let response = client
        .http
        .get(format!("{}/admin/keys", client.base))
        .header("authorization", &client.authorization)
        .send()
        .await
        .with_context(|| format!("cannot reach the coordinator at {}", client.base))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("GET /admin/keys failed: {}: {}", status, body.trim());
    }
    let keys: Vec<&str> = body.lines().collect();

    let name = out
        .file_name()
        .with_context(|| format!("{} is not a file name", out.display()))?;
    let tmp = out.with_file_name(format!("{}.tmp", name.to_string_lossy()));
    let file =
        std::fs::File::create(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
    let mut writer = minikv::backup::BackupWriter::new(std::io::BufWriter::new(file))?;
    let mut deleted = 0;
    for key in &keys {
        let response = client
            .http
            .get(client.key_url(key)?)
            .header("authorization", &client.authorization)
            .send()
            .await
            .with_context(|| format!("cannot reach the coordinator at {}", client.base))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            deleted += 1;
            continue;
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("GET {} failed: {}: {}", key, status, body.trim());
        }
        let value = response
            .bytes()
            .await
            .with_context(|| format!("cannot read the value of {}", key))?;
        writer.add(key, &value)?;
    }
    let (buffer, count) = writer.finish()?;
    let file = buffer
        .into_inner()
        .map_err(|e| anyhow::anyhow!("cannot write {}: {}", tmp.display(), e.error()))?;
    file.sync_all()?;
    std::fs::rename(&tmp, out)
        .with_context(|| format!("cannot rename {} to {}", tmp.display(), out.display()))?;
    if let Some(dir) = out.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    println!(
        "backup: {} keys written to {}; {} deleted during the backup",
        count,
        out.display(),
        deleted
    );
    Ok(())
}

fn open_backup(
    file: &Path,
) -> anyhow::Result<minikv::backup::BackupReader<std::io::BufReader<std::fs::File>>> {
    let input =
        std::fs::File::open(file).with_context(|| format!("cannot open {}", file.display()))?;
    minikv::backup::BackupReader::new(std::io::BufReader::new(input))
        .with_context(|| format!("cannot read {}", file.display()))
}

/// Reads the whole backup file to check it, then writes each key.
async fn restore(client: &Client, file: &Path) -> anyhow::Result<()> {
    let mut reader = open_backup(file)?;
    let mut total = 0u64;
    while reader
        .next_key()
        .with_context(|| format!("cannot read {}", file.display()))?
        .is_some()
    {
        total += 1;
    }

    let mut reader = open_backup(file)?;
    let mut restored = 0u64;
    while let Some((key, value)) = reader.next_key()? {
        let response = client
            .http
            .put(client.key_url(&key)?)
            .header("authorization", &client.authorization)
            .body(value)
            .send()
            .await
            .with_context(|| {
                format!(
                    "cannot reach the coordinator at {}; {} of {} keys restored",
                    client.base, restored, total
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "PUT {} failed: {}: {}; {} of {} keys restored",
                key,
                status,
                body.trim(),
                restored,
                total
            );
        }
        restored += 1;
    }
    println!("restore: {} keys written from {}", restored, file.display());
    Ok(())
}

/// Writes the CA (unless `out` already holds one) and a certificate and key
/// for each name.
fn certs(args: &CertsArgs) -> anyhow::Result<()> {
    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("cannot create {}", args.out.display()))?;
    let (ca_cert_path, ca_key_path) = (args.out.join("ca.pem"), args.out.join("ca-key.pem"));
    let ca = if ca_key_path.exists() {
        let key = std::fs::read_to_string(&ca_key_path)
            .with_context(|| format!("cannot read {}", ca_key_path.display()))?;
        println!("using the CA of {}", ca_cert_path.display());
        minikv::certs::Authority::from_key_pem(&key)?
    } else {
        let ca = minikv::certs::Authority::generate()?;
        write_file(&ca_cert_path, ca.cert_pem().as_bytes(), false)?;
        write_file(&ca_key_path, ca.key_pem().as_bytes(), true)?;
        println!(
            "wrote {} and {}",
            ca_cert_path.display(),
            ca_key_path.display()
        );
        ca
    };
    for name in &args.names {
        let node = ca.node_certificate(name)?;
        let (cert_path, key_path) = (
            args.out.join(format!("{}.pem", name)),
            args.out.join(format!("{}-key.pem", name)),
        );
        write_file(&cert_path, node.cert_pem.as_bytes(), false)?;
        write_file(&key_path, node.key_pem.as_bytes(), true)?;
        println!("wrote {} and {}", cert_path.display(), key_path.display());
    }
    Ok(())
}

/// Writes `content` to `path`, readable by its owner only when `private`.
fn write_file(path: &Path, content: &[u8], private: bool) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(content)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}
