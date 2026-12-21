//! A volume server keeps exactly its live blobs across a restart. The unit
//! tests of `volume::blob` cover the store itself: deletes, overwrites, torn
//! writes and damaged records.

mod support;

use reqwest::StatusCode;
use std::time::{Duration, Instant};
use support::{Cluster, json};

/// The number of blobs a volume holds, from its `/health` endpoint, once it
/// answers.
async fn volume_keys(cluster: &Cluster, volume: usize) -> u64 {
    let url = format!("{}/health", cluster.volume_urls[volume]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(response) = cluster.client.get(&url).send().await {
            return json(response).await["total_keys"].as_u64().unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "the volume does not answer:\n{}",
            cluster.volumes[volume].log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_volume_server_keeps_only_its_live_blobs() {
    let mut cluster = Cluster::start(1);
    cluster.wait_ready(1).await;

    for i in 0..5 {
        let response = cluster
            .client
            .put(cluster.url(&format!("/restart-{}", i)))
            .body(format!("value {}", i))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for i in [1, 3] {
        let response = cluster
            .client
            .delete(cluster.url(&format!("/restart-{}", i)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(volume_keys(&cluster, 0).await, 3);

    cluster.volumes[0].restart();
    assert_eq!(volume_keys(&cluster, 0).await, 3);
    cluster.wait_ready(1).await;

    for i in [0, 2, 4] {
        let response = cluster
            .client
            .get(cluster.url(&format!("/restart-{}", i)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET restart-{}", i);
        assert_eq!(response.text().await.unwrap(), format!("value {}", i));
    }
    for i in [1, 3] {
        let response = cluster
            .client
            .get(cluster.url(&format!("/restart-{}", i)))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "GET restart-{}",
            i
        );
    }
}
