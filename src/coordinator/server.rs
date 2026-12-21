use crate::common::{CoordinatorConfig, Result};
use crate::coordinator::grpc::CoordGrpcService;
use crate::coordinator::http::{CoordState, HttpGuard, REQUEST_TIMEOUT, create_router};
use crate::coordinator::metadata::MetadataStore;
use crate::coordinator::objects::ObjectStore;
use crate::coordinator::placement::PlacementManager;
use crate::coordinator::raft_node::{RaftNode, start_raft_tasks};
use crate::coordinator::state;
use std::sync::{Arc, Mutex};

pub struct Coordinator {
    config: CoordinatorConfig,
    node_id: String,
}

impl Coordinator {
    pub fn new(config: CoordinatorConfig, node_id: String) -> Self {
        Self { config, node_id }
    }

    pub async fn serve(self) -> Result<()> {
        tracing::info!("Starting coordinator: {}", self.node_id);
        tracing::info!("  HTTP API: {}", self.config.bind_addr);
        tracing::info!("  gRPC API: {}", self.config.grpc_addr);
        tracing::info!("  DB path: {}", self.config.db_path.display());
        tracing::info!("  Replicas: {}", self.config.replicas);

        crate::common::tls::install_crypto_provider();
        crate::common::tls::set_grpc_client_tls(self.config.tls.grpc_client());
        let http_tls = self.config.tls.http_server().await?;

        let metadata = Arc::new(MetadataStore::open(&self.config.db_path)?);

        // Starts the clock of `minikv_uptime_seconds`.
        std::sync::LazyLock::force(&crate::common::METRICS);

        let placement = Arc::new(Mutex::new(PlacementManager::new(self.config.replicas)));

        let raft = Arc::new(RaftNode::with_config(
            self.node_id.clone(),
            self.config.peers.clone(),
            Some(self.config.db_path.join("raft")),
            self.config.election_timeout_ms,
            self.config.heartbeat_interval_ms,
        )?);
        tracing::info!("  Raft peers: {:?}", raft.get_peers());
        raft.set_snapshot_every(self.config.snapshot_every);
        raft.set_state_machine(Arc::new(state::MetadataMachine(metadata.clone())))?;
        let _raft_handle = start_raft_tasks(raft.clone());

        let objects = ObjectStore::new(metadata.clone(), placement.clone(), raft.clone());
        let http_state = CoordState {
            metadata: metadata.clone(),
            placement: placement.clone(),
            raft: raft.clone(),
            objects: objects.clone(),
        };
        let http_router = create_router(
            http_state,
            HttpGuard {
                token: self.config.token.clone(),
                max_value_bytes: self.config.max_value_bytes,
            },
        );
        let http_server = axum_server::bind_rustls(self.config.bind_addr, http_tls)
            .serve(http_router.into_make_service());

        let grpc_service = CoordGrpcService::with_raft(raft.clone());
        let grpc_listener = tokio::net::TcpListener::bind(self.config.grpc_addr).await?;
        let grpc_incoming =
            tonic::transport::server::TcpIncoming::from_listener(grpc_listener, true, None)
                .map_err(|e| crate::Error::Internal(format!("gRPC listener error: {}", e)))?;
        let grpc_server = tonic::transport::Server::builder()
            .tls_config(self.config.tls.grpc_server())
            .map_err(|e| crate::Error::InvalidConfig(format!("TLS: {}", e)))?
            .timeout(REQUEST_TIMEOUT)
            .add_service(grpc_service.into_server())
            .serve_with_incoming(grpc_incoming);

        tracing::info!("Coordinator ready ({:?})", raft.get_role());

        tokio::select! {
            res = http_server => {
                if let Err(e) = res {
                    tracing::error!("HTTP server error: {}", e);
                }
            }
            res = grpc_server => {
                if let Err(e) = res {
                    tracing::error!("gRPC server error: {}", e);
                }
            }
            reason = raft.halted() => {
                return Err(crate::Error::Raft(reason));
            }
        }

        Ok(())
    }
}
