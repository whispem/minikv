//! HTTP API for the coordinator.
//!
//! Serves the key-value and S3 routes, the volume heartbeats, the health
//! checks, `/admin/status` and `/metrics`.

/// Header that asked for an expiration time. minikv does not implement TTLs.
const TTL_HEADER: &str = "x-minikv-ttl";

/// Single-segment routes that took a JSON body until 2.0.2. Since `/:key`
/// matches them, a client still calling them would otherwise store its
/// request body under that key and get a success.
const REMOVED_WRITE_ROUTES: [&str; 2] = ["batch", "transaction"];

fn route_removed(route: &str) -> Response {
    (
        StatusCode::GONE,
        axum::Json(json!({
            "error": format!("/{} was removed in 3.0.0", route),
        })),
    )
        .into_response()
}

/// Answers `501 Not Implemented` to a write that asks for an expiration
/// time, rather than storing the value without one.
fn ttl_not_implemented() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        axum::Json(json!({
            "error": "not implemented",
            "feature": "ttl",
            "roadmap": "unscheduled",
        })),
    )
        .into_response()
}

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde_json::json;
use std::sync::Arc;

use crate::common::Token;
use crate::coordinator::metadata::MetadataStore;
use crate::coordinator::objects::{ObjectError, ObjectStore, VolumeHeartbeat};
use crate::coordinator::placement::PlacementManager;
use crate::coordinator::raft_node::{RaftNode, RaftRole};
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::header;
use axum::middleware::{self, Next};
use axum::response::Response;
use std::time::Duration;
use tokio::sync::Semaphore;

impl IntoResponse for ObjectError {
    fn into_response(self) -> Response {
        let status = match &self {
            ObjectError::InvalidKey(_) => StatusCode::BAD_REQUEST,
            ObjectError::NotFound => StatusCode::NOT_FOUND,
            ObjectError::NotLeader(_) | ObjectError::NoVolumes | ObjectError::Consensus(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            ObjectError::Volume(_) => StatusCode::BAD_GATEWAY,
            ObjectError::Metadata(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let mut response = (status, self.to_string()).into_response();
        if let ObjectError::NotLeader(Some(leader)) = &self
            && let Ok(value) = axum::http::HeaderValue::from_str(leader)
        {
            response.headers_mut().insert("x-minikv-leader", value);
        }
        response
    }
}

#[derive(Clone)]
pub struct CoordState {
    pub metadata: Arc<MetadataStore>,
    pub placement: Arc<std::sync::Mutex<PlacementManager>>,
    pub raft: Arc<RaftNode>,
    pub objects: ObjectStore,
}

async fn s3_put_object(
    State(state): State<CoordState>,
    Path((bucket, key)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    if headers.contains_key(TTL_HEADER) {
        return ttl_not_implemented();
    }
    let full_key = format!("{}/{}", bucket, key);

    match state.objects.put(&full_key, body.to_vec()).await {
        Ok(stored) => (
            StatusCode::OK,
            format!(
                "PUT S3 {}/{} committed via 2PC on {} volume(s) ({} bytes)",
                bucket,
                key,
                stored.replicas.len(),
                stored.size
            ),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn s3_get_object(
    State(state): State<CoordState>,
    Path((bucket, key)): Path<(String, String)>,
) -> Response {
    let full_key = format!("{}/{}", bucket, key);
    match state.objects.get(&full_key).await {
        Ok(data) => (StatusCode::OK, data).into_response(),
        Err(ObjectError::NotFound) => (
            StatusCode::NOT_FOUND,
            format!("S3 object {}/{} not found", bucket, key),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn s3_delete_object(
    State(state): State<CoordState>,
    Path((bucket, key)): Path<(String, String)>,
) -> Response {
    let full_key = format!("{}/{}", bucket, key);
    match state.objects.delete(&full_key).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn kv_put(
    State(state): State<CoordState>,
    Path(key): Path<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    if headers.contains_key(TTL_HEADER) {
        return ttl_not_implemented();
    }
    if REMOVED_WRITE_ROUTES.contains(&key.as_str()) {
        return route_removed(&key);
    }
    match state.objects.put(&key, body.to_vec()).await {
        Ok(stored) => (
            StatusCode::OK,
            format!(
                "PUT {} committed via 2PC on {} volume(s) ({} bytes)",
                key,
                stored.replicas.len(),
                stored.size
            ),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

async fn kv_get(State(state): State<CoordState>, Path(key): Path<String>) -> Response {
    match state.objects.get(&key).await {
        Ok(data) => (StatusCode::OK, data).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn kv_delete(State(state): State<CoordState>, Path(key): Path<String>) -> Response {
    match state.objects.delete(&key).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn volume_heartbeat(
    State(state): State<CoordState>,
    axum::Json(heartbeat): axum::Json<VolumeHeartbeat>,
) -> Response {
    match state.objects.record_heartbeat(heartbeat) {
        Ok(()) => (
            StatusCode::OK,
            axum::Json(json!({ "ok": true, "leader": state.raft.get_leader() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// What a coordinator requires of an HTTP request.
#[derive(Clone, Debug)]
pub struct HttpGuard {
    /// Carried by every request but the health checks.
    pub token: Token,
    /// Largest body accepted: a larger one gets `413 Payload Too Large`.
    pub max_value_bytes: usize,
}

/// A request that takes longer gets `503`. A write that times out may still
/// be applied: the client cannot tell.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Requests served at the same time by one coordinator, health checks apart.
/// One more gets `503` at once, instead of waiting.
pub const MAX_CONCURRENT_REQUESTS: usize = 1024;

pub fn create_router(state: CoordState, guard: HttpGuard) -> Router {
    let protected = Router::new()
        .route(
            "/s3/:bucket/:key",
            axum::routing::put(s3_put_object)
                .get(s3_get_object)
                .delete(s3_delete_object),
        )
        .route(
            "/:key",
            axum::routing::get(kv_get)
                .put(kv_put)
                .post(kv_put)
                .delete(kv_delete),
        )
        .route(
            "/internal/volumes/heartbeat",
            axum::routing::post(volume_heartbeat),
        )
        .route("/admin/status", axum::routing::get(admin_status))
        .route("/admin/keys", axum::routing::get(admin_keys))
        .route("/metrics", axum::routing::get(metrics))
        .layer(DefaultBodyLimit::max(guard.max_value_bytes))
        .route_layer(middleware::from_fn_with_state(
            Arc::new(guard.token.clone()),
            require_token,
        ))
        .route_layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            limit_requests,
        ));
    // Maintenance reads every blob: it has no time limit, and runs one at a
    // time.
    let maintenance = Router::new()
        .route("/admin/verify", axum::routing::post(admin_verify))
        .route("/admin/repair", axum::routing::post(admin_repair))
        .route("/admin/compact", axum::routing::post(admin_compact))
        .route_layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(1)),
            one_at_a_time,
        ))
        .route_layer(middleware::from_fn_with_state(
            Arc::new(guard.token.clone()),
            require_token,
        ));
    Router::new()
        .route("/health/ready", axum::routing::get(health_ready))
        .route("/health/live", axum::routing::get(health_live))
        .merge(protected)
        .merge(maintenance)
        .with_state(state)
}

async fn one_at_a_time(
    State(slot): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(_slot) = slot.try_acquire() else {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({ "error": "another verify, repair or compact is running" })),
        )
            .into_response();
    };
    next.run(request).await
}

fn report<T: serde::Serialize>(result: Result<T, ObjectError>) -> Response {
    match result {
        Ok(report) => axum::Json(report).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn admin_verify(State(state): State<CoordState>) -> Response {
    report(state.objects.verify().await)
}

async fn admin_repair(State(state): State<CoordState>) -> Response {
    report(state.objects.repair().await)
}

async fn admin_compact(State(state): State<CoordState>) -> Response {
    report(state.objects.compact().await)
}

async fn require_token(State(token): State<Arc<Token>>, request: Request, next: Next) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if token.authorizes(authorization) {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        axum::Json(json!({ "error": "missing or wrong token" })),
    )
        .into_response()
}

async fn limit_requests(
    State(slots): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(_slot) = slots.try_acquire() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "error": "too many requests at the same time" })),
        )
            .into_response();
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, next.run(request)).await {
        Ok(response) => response,
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "error": format!("no answer within {} s", REQUEST_TIMEOUT.as_secs())
            })),
        )
            .into_response(),
    }
}

async fn health_ready(State(state): State<CoordState>) -> impl IntoResponse {
    let volumes = state.objects.live_volumes();
    let leader = state.raft.get_leader();

    if !volumes.is_empty() && leader.is_some() {
        (
            StatusCode::OK,
            axum::Json(json!({
                "ready": true,
                "healthy_volumes": volumes.len(),
                "is_leader": state.raft.is_leader(),
                "leader": leader,
            })),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "ready": false,
                "healthy_volumes": volumes.len(),
                "is_leader": state.raft.is_leader(),
                "leader": leader,
                "reason": if volumes.is_empty() { "No healthy volumes" } else { "No Raft leader" }
            })),
        )
    }
}

async fn health_live() -> impl IntoResponse {
    (
        StatusCode::OK,
        axum::Json(json!({
            "alive": true,
            "version": env!("CARGO_PKG_VERSION"),
            "timestamp": crate::common::timestamp_now(),
        })),
    )
}

/// The Raft state of this coordinator and what it sees of the cluster.
/// `nb_s3_objects` counts every key of the metadata store, S3 or not; it is
/// `null` when the store cannot be listed.
/// Every key, one per line: keys hold no control character.
async fn admin_keys(State(state): State<CoordState>) -> Response {
    match state.objects.list().await {
        Ok(keys) => {
            let mut body = String::new();
            for key in keys {
                body.push_str(&key);
                body.push('\n');
            }
            body.into_response()
        }
        Err(e) => e.into_response(),
    }
}

async fn admin_status(State(state): State<CoordState>) -> impl IntoResponse {
    let role = match state.raft.get_role() {
        RaftRole::Leader => "Leader",
        RaftRole::Candidate => "Candidate",
        RaftRole::Follower => "Follower",
    };
    let nb_peers = state.raft.get_peers().len();
    let volumes = state.objects.live_volumes();
    let nb_volumes = volumes.len();
    let volume_ids: Vec<_> = volumes.iter().map(|v| v.volume_id.clone()).collect();
    let nb_s3_objects = match state.metadata.list_keys() {
        Ok(keys) => Some(keys.len()),
        Err(e) => {
            tracing::warn!("Cannot count the keys for /admin/status: {}", e);
            None
        }
    };
    axum::Json(json!({
        "node_id": state.raft.node_id(),
        "role": role,
        "is_leader": role == "Leader",
        "leader": state.raft.get_leader(),
        "term": state.raft.get_term(),
        "commit_index": state.raft.commit_index(),
        "last_applied": state.raft.last_applied(),
        "last_log_index": state.raft.last_log_index(),
        "snapshot_index": state.raft.snapshot_index(),
        "nb_peers": nb_peers,
        "nb_volumes": nb_volumes,
        "volume_ids": volume_ids,
        "nb_s3_objects": nb_s3_objects
    }))
}

/// Escapes a label value of the Prometheus text format.
fn label_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Starts a metric family: its `# HELP` and `# TYPE` lines.
fn metric_family(out: &mut String, name: &str, kind: &str, help: &str) {
    out.push_str(&format!(
        "# HELP {} {}\n# TYPE {} {}\n",
        name, help, name, kind
    ));
}

/// Metrics in the Prometheus text format (version 0.0.4). Only values that
/// minikv measures are exported.
pub async fn metrics(State(state): State<CoordState>) -> impl IntoResponse {
    let mut out = String::new();
    let volumes = state.objects.live_volumes();

    metric_family(
        &mut out,
        "minikv_healthy_volumes",
        "gauge",
        "Volumes whose last heartbeat is recent.",
    );
    out += &format!("minikv_healthy_volumes {}\n", volumes.len());

    metric_family(
        &mut out,
        "minikv_total_keys",
        "gauge",
        "Blobs held by the healthy volumes, from their heartbeats. Every replica, \
         every stored version and every orphan counts: this is not a number of keys.",
    );
    let total_keys: u64 = volumes.iter().map(|v| v.total_keys).sum();
    out += &format!("minikv_total_keys {}\n", total_keys);

    metric_family(
        &mut out,
        "minikv_volume_bytes",
        "gauge",
        "Bytes of values held by a volume, from its last heartbeat.",
    );
    for v in &volumes {
        out += &format!(
            "minikv_volume_bytes{{volume_id=\"{}\"}} {}\n",
            label_value(&v.volume_id),
            v.total_bytes
        );
    }

    metric_family(
        &mut out,
        "minikv_volume_total_keys",
        "gauge",
        "Blobs held by a volume, from its last heartbeat.",
    );
    for v in &volumes {
        out += &format!(
            "minikv_volume_total_keys{{volume_id=\"{}\"}} {}\n",
            label_value(&v.volume_id),
            v.total_keys
        );
    }

    metric_family(
        &mut out,
        "minikv_raft_role",
        "gauge",
        "Raft role of this coordinator: 1 for its current role, 0 for the others.",
    );
    let role = state.raft.get_role();
    for (name, current) in [
        ("leader", role == RaftRole::Leader),
        ("candidate", role == RaftRole::Candidate),
        ("follower", role == RaftRole::Follower),
    ] {
        out += &format!(
            "minikv_raft_role{{role=\"{}\"}} {}\n",
            name,
            u8::from(current)
        );
    }

    metric_family(
        &mut out,
        "minikv_raft_term",
        "gauge",
        "Current Raft term of this coordinator.",
    );
    out += &format!("minikv_raft_term {}\n", state.raft.get_term());

    metric_family(
        &mut out,
        "minikv_raft_commit_index",
        "gauge",
        "Index of the last Raft log entry known to be committed.",
    );
    out += &format!("minikv_raft_commit_index {}\n", state.raft.commit_index());

    metric_family(
        &mut out,
        "minikv_uptime_seconds",
        "gauge",
        "Seconds since the coordinator started.",
    );
    out += &format!(
        "minikv_uptime_seconds {}\n",
        crate::common::METRICS.uptime_seconds()
    );

    // Left out, rather than reported as 0, when the store cannot be listed.
    match state.metadata.list_keys() {
        Ok(keys) => {
            metric_family(
                &mut out,
                "minikv_s3_objects_total",
                "gauge",
                "Keys in the metadata store, S3 objects or not.",
            );
            out += &format!("minikv_s3_objects_total {}\n", keys.len());
        }
        Err(e) => tracing::warn!("Cannot count the keys for /metrics: {}", e),
    }

    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
}
