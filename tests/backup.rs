//! `minikv backup` saves every key, KV and S3, with its value; `minikv
//! restore` writes them to another cluster, and refuses a damaged file
//! before writing anything.

mod support;

use reqwest::StatusCode;
use std::fs;
use support::{Cluster, stderr};

fn keys() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("plain", b"value".to_vec()),
        ("photos/cat.png", vec![0x89, b'P', b'N', b'G', 0, 0xff]),
        ("spaces and ? # % & =", b"odd name".to_vec()),
        ("empty", Vec::new()),
        (
            "large",
            (0..1_000_000u32).map(|i| (i % 251) as u8).collect(),
        ),
    ]
}

async fn put(cluster: &Cluster, key: &str, value: &[u8]) {
    let mut url = reqwest::Url::parse(&cluster.url).unwrap();
    url.path_segments_mut().unwrap().push(key);
    let response = cluster
        .client
        .put(url)
        .body(value.to_vec())
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "PUT {}: {}",
        key,
        response.status()
    );
}

async fn get(cluster: &Cluster, key: &str) -> (StatusCode, Vec<u8>) {
    let mut url = reqwest::Url::parse(&cluster.url).unwrap();
    url.path_segments_mut().unwrap().push(key);
    let response = cluster.client.get(url).send().await.unwrap();
    (response.status(), response.bytes().await.unwrap().to_vec())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_restores_every_key_on_another_cluster() {
    let source = Cluster::start(1);
    source.wait_ready(1).await;
    for (key, value) in keys() {
        put(&source, key, &value).await;
    }
    let s3 = source
        .client
        .put(source.url("/s3/bucket/report.txt"))
        .body("from s3")
        .send()
        .await
        .unwrap();
    assert!(s3.status().is_success());

    let file = source.dir.path().join("minikv.backup");
    let backup = source.cli(&[
        "backup",
        "--out",
        file.to_str().unwrap(),
        "--coordinator",
        &source.url,
    ]);
    assert!(backup.status.success(), "{}", stderr(&backup));
    assert!(
        String::from_utf8_lossy(&backup.stdout).contains("6 keys written"),
        "{}",
        String::from_utf8_lossy(&backup.stdout)
    );

    let target = Cluster::start(1);
    target.wait_ready(1).await;
    let damaged = target.dir.path().join("damaged.backup");
    let mut bytes = fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&damaged, &bytes).unwrap();
    let refused = target.cli(&[
        "restore",
        damaged.to_str().unwrap(),
        "--coordinator",
        &target.url,
    ]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("corrupted"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(get(&target, "plain").await.0, StatusCode::NOT_FOUND);

    let restore = target.cli(&[
        "restore",
        file.to_str().unwrap(),
        "--coordinator",
        &target.url,
    ]);
    assert!(restore.status.success(), "{}", stderr(&restore));
    for (key, value) in keys() {
        let (status, body) = get(&target, key).await;
        assert_eq!(status, StatusCode::OK, "GET {}", key);
        assert_eq!(body, value, "value of {}", key);
    }
    let s3 = target
        .client
        .get(target.url("/s3/bucket/report.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(s3.status(), StatusCode::OK);
    assert_eq!(s3.text().await.unwrap(), "from s3");
}
