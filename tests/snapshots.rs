//! Raft log compaction and snapshots, with real coordinators that compact
//! their log every 50 applied entries.

mod support;

use reqwest::StatusCode;
use serde_json::Value;
use std::time::{Duration, Instant};
use support::RaftCluster;

const SNAPSHOT_EVERY: &str = "50";

async fn put(cluster: &RaftCluster, leader: usize, key: &str) {
    let response = cluster
        .client
        .put(cluster.url(leader, &format!("/{}", key)))
        .body(format!("value of {}", key))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "PUT {}", key);
}

async fn get(cluster: &RaftCluster, coordinator: usize, key: &str) -> (StatusCode, String) {
    let response = cluster
        .client
        .get(cluster.url(coordinator, &format!("/{}", key)))
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

async fn status_field(cluster: &RaftCluster, coordinator: usize, field: &str) -> u64 {
    let status: Option<Value> = cluster.status(coordinator).await;
    status.and_then(|s| s[field].as_u64()).unwrap_or(0)
}

/// Waits until coordinator `index` has applied entry `applied`.
async fn wait_applied(cluster: &RaftCluster, index: usize, applied: u64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while status_field(cluster, index, "last_applied").await < applied {
        assert!(
            Instant::now() < deadline,
            "coordinator {} did not reach entry {}:\n{}",
            index,
            applied,
            cluster.coordinators[index].log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_behind_the_snapshot_catches_up_from_it() {
    let cluster = RaftCluster::start_with(3, 2, 2, &["--snapshot-every", SNAPSHOT_EVERY]);
    let mut cluster = cluster;
    let leader = cluster.wait_leader(2).await;
    let follower = (leader + 1) % 3;

    put(&cluster, leader, "before").await;
    cluster.coordinators[follower].stop();
    for i in 0..150 {
        put(&cluster, leader, &format!("key-{}", i)).await;
    }
    let applied = status_field(&cluster, leader, "last_applied").await;
    assert!(
        status_field(&cluster, leader, "snapshot_index").await >= 50,
        "the leader did not compact its log"
    );

    cluster.coordinators[follower].start_again();
    wait_applied(&cluster, follower, applied).await;
    assert!(
        cluster.coordinators[follower]
            .log()
            .contains("installed a snapshot"),
        "{}",
        cluster.coordinators[follower].log()
    );
    for key in ["before", "key-0", "key-75", "key-149"] {
        let (status, body) = get(&cluster, follower, key).await;
        assert_eq!(status, StatusCode::OK, "GET {} on the follower", key);
        assert_eq!(body, format!("value of {}", key));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_coordinator_resumes_after_its_snapshot() {
    let mut cluster = RaftCluster::start_with(3, 2, 2, &["--snapshot-every", SNAPSHOT_EVERY]);
    let leader = cluster.wait_leader(2).await;
    for i in 0..120 {
        put(&cluster, leader, &format!("key-{}", i)).await;
    }
    let follower = (leader + 1) % 3;
    wait_applied(
        &cluster,
        follower,
        status_field(&cluster, leader, "last_applied").await,
    )
    .await;
    let snapshot = status_field(&cluster, follower, "snapshot_index").await;
    assert!(snapshot >= 50, "snapshot at entry {}", snapshot);

    cluster.coordinators[follower].restart();
    let deadline = Instant::now() + Duration::from_secs(30);
    while status_field(&cluster, follower, "snapshot_index").await < snapshot {
        assert!(
            Instant::now() < deadline,
            "{}",
            cluster.coordinators[follower].log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for key in ["key-0", "key-119"] {
        let (status, body) = get(&cluster, follower, key).await;
        assert_eq!(status, StatusCode::OK, "GET {}", key);
        assert_eq!(body, format!("value of {}", key));
    }
}
