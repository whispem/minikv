use crate::coordinator::raft_node::RaftNode;
use crate::proto::coordinator_internal_server::{CoordinatorInternal, CoordinatorInternalServer};
use crate::proto::*;
use std::sync::Arc;
use tonic::{Request, Response, Status};

pub struct CoordGrpcService {
    raft: Option<Arc<RaftNode>>,
}

impl Default for CoordGrpcService {
    fn default() -> Self {
        Self::new()
    }
}

impl CoordGrpcService {
    pub fn new() -> Self {
        Self { raft: None }
    }

    pub fn with_raft(raft: Arc<RaftNode>) -> Self {
        Self { raft: Some(raft) }
    }

    pub fn into_server(self) -> CoordinatorInternalServer<Self> {
        CoordinatorInternalServer::new(self)
    }

    fn raft(&self) -> Result<&Arc<RaftNode>, Status> {
        self.raft
            .as_ref()
            .ok_or_else(|| Status::unavailable("raft is not running on this coordinator"))
    }
}

#[tonic::async_trait]
impl CoordinatorInternal for CoordGrpcService {
    async fn request_vote(
        &self,
        req: Request<VoteRequest>,
    ) -> Result<Response<VoteResponse>, Status> {
        let response = self.raft()?.handle_request_vote(req.into_inner().into());
        Ok(Response::new(response.into()))
    }

    async fn append_entries(
        &self,
        req: Request<AppendRequest>,
    ) -> Result<Response<AppendResponse>, Status> {
        let response = self.raft()?.handle_append_entries(req.into_inner().into());
        Ok(Response::new(response.into()))
    }

    async fn install_snapshot(
        &self,
        req: Request<SnapshotChunk>,
    ) -> Result<Response<SnapshotResponse>, Status> {
        let (term, success) = self
            .raft()?
            .handle_install_snapshot(req.into_inner().into());
        Ok(Response::new(SnapshotResponse { term, success }))
    }

    async fn read_index(
        &self,
        _req: Request<ReadIndexRequest>,
    ) -> Result<Response<ReadIndexResponse>, Status> {
        let raft = self.raft()?;
        let response = match raft.read_index().await {
            Ok(read_index) => ReadIndexResponse {
                is_leader: true,
                read_index,
                leader_id: raft.node_id().to_string(),
            },
            Err(_) => ReadIndexResponse {
                is_leader: false,
                read_index: 0,
                leader_id: raft.get_leader().unwrap_or_default(),
            },
        };
        Ok(Response::new(response))
    }
}
