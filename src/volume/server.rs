use crate::common::{NodeTls, Result, Token, WalSyncPolicy};
use crate::volume::blob::BlobStore;
use crate::volume::grpc::VolumeGrpcService;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::transport::server::TcpIncoming;

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
const GRPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct VolumeServerConfig {
    pub volume_id: String,
    pub http_addr: SocketAddr,
    pub grpc_addr: SocketAddr,
    pub advertise_grpc: String,
    pub data_path: PathBuf,
    pub wal_path: PathBuf,
    /// HTTPS addresses of the coordinators.
    pub coordinators: Vec<String>,
    pub heartbeat_interval: Duration,
    /// Certificate, key and CA of the node.
    pub tls: NodeTls,
    /// Carried by the heartbeats.
    pub token: Token,
}

pub struct VolumeServer {
    config: VolumeServerConfig,
    store: Arc<Mutex<BlobStore>>,
}

#[derive(Clone)]
struct HttpState {
    volume_id: String,
    store: Arc<Mutex<BlobStore>>,
}

impl VolumeServer {
    pub fn open(config: VolumeServerConfig) -> Result<Self> {
        let store = BlobStore::open(&config.data_path, &config.wal_path, WalSyncPolicy::Always)?;
        Ok(Self {
            config,
            store: Arc::new(Mutex::new(store)),
        })
    }

    pub fn store(&self) -> Arc<Mutex<BlobStore>> {
        self.store.clone()
    }

    pub async fn serve(self) -> Result<()> {
        let config = self.config;
        tracing::info!("Starting volume: {}", config.volume_id);
        tracing::info!("  HTTP: {}", config.http_addr);
        tracing::info!(
            "  gRPC: {} (advertised as {})",
            config.grpc_addr,
            config.advertise_grpc
        );
        tracing::info!("  Coordinators: {:?}", config.coordinators);

        crate::common::tls::install_crypto_provider();
        let http_tls = config.tls.http_server().await?;
        let heartbeat_client = config.tls.https_client(HEARTBEAT_TIMEOUT)?;

        let grpc_listener = tokio::net::TcpListener::bind(config.grpc_addr).await?;
        let incoming = TcpIncoming::from_listener(grpc_listener, true, None)
            .map_err(|e| crate::Error::Internal(format!("gRPC listener error: {}", e)))?;
        let service = VolumeGrpcService::with_store(config.volume_id.clone(), self.store.clone());
        let grpc_server = tonic::transport::Server::builder()
            .tls_config(config.tls.grpc_server())
            .map_err(|e| crate::Error::InvalidConfig(format!("TLS: {}", e)))?
            .timeout(GRPC_REQUEST_TIMEOUT)
            .add_service(service.into_server())
            .serve_with_incoming(incoming);

        let app = Router::new()
            .route("/health", get(health))
            .with_state(HttpState {
                volume_id: config.volume_id.clone(),
                store: self.store.clone(),
            });
        let http_server =
            axum_server::bind_rustls(config.http_addr, http_tls).serve(app.into_make_service());

        tokio::spawn(heartbeat_loop(
            config.clone(),
            heartbeat_client,
            self.store.clone(),
        ));

        tokio::select! {
            result = grpc_server => {
                result.map_err(|e| crate::Error::Internal(format!("gRPC server error: {}", e)))?
            }
            result = http_server => result?,
        }
        Ok(())
    }
}

async fn health(State(state): State<HttpState>) -> Json<Value> {
    let stats = state.store.lock().unwrap().stats();
    Json(json!({
        "status": "ok",
        "volume_id": state.volume_id,
        "total_keys": stats.total_keys,
        "total_bytes": stats.total_bytes,
    }))
}

async fn heartbeat_loop(
    config: VolumeServerConfig,
    client: reqwest::Client,
    store: Arc<Mutex<BlobStore>>,
) {
    let http_address = format!("https://{}", config.http_addr);
    let authorization = config.token.header_value();
    let mut reachable = vec![false; config.coordinators.len()];
    let mut ticker = tokio::time::interval(config.heartbeat_interval);
    loop {
        ticker.tick().await;
        let stats = store.lock().unwrap().stats();
        let payload = json!({
            "volume_id": config.volume_id,
            "grpc_address": config.advertise_grpc,
            "http_address": http_address,
            "total_keys": stats.total_keys,
            "total_bytes": stats.total_bytes,
            "free_bytes": 0,
        })
        .to_string();

        let sends = config.coordinators.iter().map(|coordinator| {
            let url = format!(
                "{}/internal/volumes/heartbeat",
                coordinator.trim_end_matches('/')
            );
            client
                .post(url)
                .header("content-type", "application/json")
                .header("authorization", &authorization)
                .body(payload.clone())
                .send()
        });
        let results = join_all(sends).await;

        for ((coordinator, result), was_reachable) in config
            .coordinators
            .iter()
            .zip(results)
            .zip(reachable.iter_mut())
        {
            let ok = matches!(&result, Ok(response) if response.status().is_success());
            if ok && !*was_reachable {
                tracing::info!("Registered with coordinator {}", coordinator);
            }
            if !ok && *was_reachable {
                tracing::warn!("Coordinator {} stopped answering heartbeats", coordinator);
            }
            *was_reachable = ok;
        }
    }
}
