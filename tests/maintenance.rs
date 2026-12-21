//! Verify, repair and compact on a cluster of 3 volumes with 2 replicas: a
//! corrupted copy and a volume gone are found, repaired from the healthy
//! copies, and compaction reclaims the space of deleted values.

mod support;

use reqwest::StatusCode;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use support::RaftCluster;

const KEYS: usize = 30;

fn value(i: usize) -> Vec<u8> {
    (0..10_000).map(|n| ((n + i * 7) % 251) as u8).collect()
}

async fn admin(cluster: &RaftCluster, leader: usize, action: &str) -> Value {
    let response = cluster
        .client
        .post(cluster.url(leader, &format!("/admin/{}", action)))
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}: {}", action, body);
    serde_json::from_str(&body).unwrap()
}

fn segments(cluster: &RaftCluster, volume: usize) -> Vec<PathBuf> {
    let dir = cluster
        .dir
        .path()
        .join(format!("vol-{}", volume))
        .join("data");
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

async fn check_values(cluster: &RaftCluster, leader: usize, keys: impl Iterator<Item = usize>) {
    for i in keys {
        let response = cluster
            .client
            .get(cluster.url(leader, &format!("/key-{}", i)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "GET key-{}", i);
        assert_eq!(
            response.bytes().await.unwrap().to_vec(),
            value(i),
            "key-{}",
            i
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_finds_damage_that_repair_fixes_and_compaction_reclaims_space() {
    let mut cluster = RaftCluster::start(1, 3, 2);
    let leader = cluster.wait_leader(3).await;
    for i in 0..KEYS {
        let response = cluster
            .client
            .put(cluster.url(leader, &format!("/key-{}", i)))
            .body(value(i))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    let report = admin(&cluster, leader, "verify").await;
    assert_eq!(report["keys"], KEYS);
    assert_eq!(report["healthy"], KEYS, "{:#}", report);
    assert_eq!(report["orphans"], 0);

    // Volume 2 is gone.
    cluster.volumes[2].stop();
    let leader = cluster.wait_leader(2).await;
    let report = admin(&cluster, leader, "verify").await;
    assert!(report["copies_on_volumes_not_live"].as_u64().unwrap() > 0);
    assert!(
        report["under_replicated"].as_u64().unwrap() > 0,
        "{:#}",
        report
    );
    assert_eq!(report["lost"], 0);

    let repair = admin(&cluster, leader, "repair").await;
    assert!(
        repair["failures"].as_array().unwrap().is_empty(),
        "{:#}",
        repair
    );
    assert!(repair["keys_moved"].as_u64().unwrap() > 0, "{:#}", repair);
    let report = admin(&cluster, leader, "verify").await;
    assert_eq!(report["healthy"], KEYS, "{:#}", report);
    assert_eq!(report["copies_on_volumes_not_live"], 0);

    // A bit flipped in the first value that volume 0 holds, while it runs:
    // every key now has its other copy on volume 1.
    let segment = segments(&cluster, 0)[0].clone();
    let mut bytes = fs::read(&segment).unwrap();
    bytes[12 + 13 + 100] ^= 0x01;
    fs::write(&segment, bytes).unwrap();
    let report = admin(&cluster, leader, "verify").await;
    assert_eq!(report["corrupted_copies"], 1, "{:#}", report);
    assert_eq!(report["under_replicated"], 1);

    let repair = admin(&cluster, leader, "repair").await;
    assert_eq!(repair["copies_written"], 1, "{:#}", repair);
    let report = admin(&cluster, leader, "verify").await;
    assert_eq!(report["healthy"], KEYS, "{:#}", report);
    assert_eq!(report["corrupted_copies"], 0);
    check_values(&cluster, leader, 0..KEYS).await;

    for i in 0..20 {
        let response = cluster
            .client
            .delete(cluster.url(leader, &format!("/key-{}", i)))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    let compaction = admin(&cluster, leader, "compact").await;
    for volume in compaction["volumes"].as_array().unwrap() {
        assert!(volume["error"].is_null(), "{:#}", compaction);
        assert!(
            volume["bytes_after"].as_u64() < volume["bytes_before"].as_u64(),
            "{:#}",
            compaction
        );
    }
    let report = admin(&cluster, leader, "verify").await;
    assert_eq!(report["keys"], KEYS - 20);
    assert_eq!(report["healthy"], KEYS - 20, "{:#}", report);

    cluster.volumes[0].restart();
    let leader = cluster.wait_leader(2).await;
    check_values(&cluster, leader, 20..KEYS).await;
}
