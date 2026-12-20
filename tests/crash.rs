//! A node killed with SIGKILL while it serves writes loses none of the
//! writes it acknowledged.
//!
//! Each test writes from several clients, kills the coordinator or the volume
//! once enough writes are acknowledged, restarts it, and reads every key
//! back. An acknowledged key must hold its value; a key whose write got no
//! answer may hold its value or be missing, but nothing else.

mod support;

use reqwest::StatusCode;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::Cluster;

const WRITERS: usize = 4;
const ROUNDS: usize = 3;
const ACKED_BEFORE_KILL: usize = 40;

#[derive(Default)]
struct Writes {
    acked: Mutex<HashMap<String, Vec<u8>>>,
    unanswered: Mutex<HashMap<String, Vec<u8>>>,
}

/// The value of write `n`: a few bytes to 64 KiB, so that a kill lands in
/// writes of every size.
fn value(n: usize) -> Vec<u8> {
    let size = [16, 1024, 64 * 1024][n % 3];
    let mut value = format!("value-{}-", n).into_bytes();
    value.resize(size, b'a' + (n % 26) as u8);
    value
}

/// Writes keys from `WRITERS` clients until `stop` is set.
fn start_writers(
    cluster: &Cluster,
    round: usize,
    writes: &Arc<Writes>,
    stop: &Arc<AtomicBool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let counter = Arc::new(AtomicUsize::new(0));
    (0..WRITERS)
        .map(|_| {
            let (client, base) = (cluster.client.clone(), cluster.url(""));
            let (writes, stop, counter) = (writes.clone(), stop.clone(), counter.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let key = format!("crash-{}-{}", round, n);
                    let value = value(n);
                    let answer = client
                        .put(format!("{}/{}", base, key))
                        .body(value.clone())
                        .send()
                        .await;
                    match answer {
                        Ok(response) if response.status().is_success() => {
                            writes.acked.lock().unwrap().insert(key, value);
                        }
                        Ok(_) => {}
                        Err(_) => {
                            writes.unanswered.lock().unwrap().insert(key, value);
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            })
        })
        .collect()
}

async fn wait_acked(writes: &Writes, count: usize) {
    for _ in 0..600 {
        if writes.acked.lock().unwrap().len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("fewer than {} writes acknowledged in 30 s", count);
}

async fn check_reads(cluster: &Cluster, writes: &Writes) {
    let acked = writes.acked.lock().unwrap().clone();
    let unanswered = writes.unanswered.lock().unwrap().clone();
    for (key, expected) in &acked {
        let response = cluster
            .client
            .get(cluster.url(&format!("/{}", key)))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "acknowledged {} is missing",
            key
        );
        assert_eq!(
            &response.bytes().await.unwrap()[..],
            &expected[..],
            "{}",
            key
        );
    }
    for (key, expected) in &unanswered {
        let response = cluster
            .client
            .get(cluster.url(&format!("/{}", key)))
            .send()
            .await
            .unwrap();
        match response.status() {
            StatusCode::NOT_FOUND => {}
            StatusCode::OK => {
                assert_eq!(
                    &response.bytes().await.unwrap()[..],
                    &expected[..],
                    "{}",
                    key
                )
            }
            status => panic!("{}: unexpected {}", key, status),
        }
    }
}

async fn crash_and_check(kill_volume: bool) {
    let mut cluster = Cluster::start(1);
    cluster.wait_ready(1).await;
    let writes = Arc::new(Writes::default());

    for round in 0..ROUNDS {
        let stop = Arc::new(AtomicBool::new(false));
        let before = writes.acked.lock().unwrap().len();
        let writers = start_writers(&cluster, round, &writes, &stop);
        wait_acked(&writes, before + ACKED_BEFORE_KILL).await;

        if kill_volume {
            cluster.volumes[0].stop();
        } else {
            cluster.coordinator.stop();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.store(true, Ordering::SeqCst);
        for writer in writers {
            writer.await.unwrap();
        }

        if kill_volume {
            cluster.volumes[0].restart();
            cluster.wait_volume_up(0).await;
        } else {
            cluster.coordinator.restart();
        }
        cluster.wait_ready(1).await;
        check_reads(&cluster, &writes).await;
    }
    assert!(writes.acked.lock().unwrap().len() >= ROUNDS * ACKED_BEFORE_KILL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coordinator_killed_during_writes_keeps_every_acknowledged_write() {
    crash_and_check(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_killed_during_writes_keeps_every_acknowledged_write() {
    crash_and_check(true).await;
}
