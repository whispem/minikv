//! Reads and writes stay linearizable while coordinators and volumes fail.
//!
//! Clients put, get and delete a few keys on three coordinators while the
//! test kills the leader with SIGKILL, freezes it with SIGSTOP (it then
//! misses the election of the next leader, and wakes up believing it still
//! leads), kills a follower or kills a volume. Every operation is recorded
//! with the time it was sent, the time its answer came and the answer. The
//! checker then looks, key by key, for an order of the operations that a
//! single copy of the key would produce and that keeps the real-time order:
//! an operation that finished before another started comes first.
//!
//! An operation without a clear answer (a timeout, a 5xx) may have taken
//! effect at any point after it was sent, or never. A read without an answer
//! tells nothing and is left out.
//!
//! The coordinators compact their Raft log every 200 entries, so that
//! snapshots are taken and installed during the faults.
//!
//! The faults are process faults: the test does not cut the network between
//! the nodes, which needs root rights.

mod support;

use reqwest::StatusCode;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::RaftCluster;

const COORDINATORS: usize = 3;
const VOLUMES: usize = 3;
const REPLICAS: usize = 2;
const KEYS: usize = 4;
const CLIENTS: usize = 6;
const RUN: Duration = Duration::from_secs(40);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause of a client between two operations, and after a refusal.
const PAUSE: Duration = Duration::from_millis(5);
const RETRY_PAUSE: Duration = Duration::from_millis(100);
/// Visited states per key after which the checker gives up.
const SEARCH_BUDGET: usize = 2_000_000;

/// An operation on one key, as the checker sees it.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// Writes value `n` of the key.
    Put(u32),
    /// Deletes the key, existing or not.
    Delete,
    /// Read this value, or nothing (404).
    Get(Option<u32>),
}

#[derive(Clone, Debug)]
struct Op {
    /// Microseconds since the start of the run.
    call: u64,
    /// `u64::MAX` for an operation without a clear answer.
    ret: u64,
    kind: Kind,
}

/// The key after `kind`, or `None` if a single copy of the key in `state`
/// could not have given that answer.
fn step(state: Option<u32>, kind: &Kind) -> Option<Option<u32>> {
    match kind {
        Kind::Put(value) => Some(Some(*value)),
        Kind::Delete => Some(None),
        Kind::Get(value) => (state == *value).then_some(state),
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Linearizable,
    NotLinearizable,
    GaveUp,
}

/// Searches for a linearization of `ops` (Wing and Gong, with the visited
/// states remembered as in Lowe's version). Operations without a clear
/// answer may be left out.
fn check(ops: &[Op]) -> Verdict {
    if has_stale_read(ops) {
        return Verdict::NotLinearizable;
    }
    let mut ops = ops.to_vec();
    ops.sort_by_key(|op| op.call);
    // A random 128-bit word per operation: the set of linearized operations
    // is remembered by the XOR of their words.
    let words: Vec<u128> = (0..ops.len()).map(|_| rand::random()).collect();
    let mut search = Search {
        ops: &ops,
        words: &words,
        done: vec![false; ops.len()],
        set: 0,
        pending: ops
            .iter()
            .enumerate()
            .filter(|(_, op)| op.ret != u64::MAX)
            .map(|(i, op)| (op.ret, i))
            .collect(),
        visited: HashSet::new(),
    };
    match search.run(None) {
        Some(true) => Verdict::Linearizable,
        Some(false) => Verdict::NotLinearizable,
        None => Verdict::GaveUp,
    }
}

/// Finds the violations that need no search, quickly even in a history
/// that the search would take long to refuse: a read of a value never
/// written, a read that ended before the write of its value started, and a
/// read that started after its value was overwritten (the write of the value
/// ended before another write started, which ended before the read started).
/// Values are unique, so nothing can write the value again.
fn has_stale_read(ops: &[Op]) -> bool {
    let puts: HashMap<u32, &Op> = ops
        .iter()
        .filter_map(|op| match op.kind {
            Kind::Put(value) => Some((value, op)),
            _ => None,
        })
        .collect();
    let answered_puts: Vec<&Op> = puts
        .values()
        .copied()
        .filter(|op| op.ret != u64::MAX)
        .collect();
    ops.iter().any(|read| {
        let Kind::Get(Some(value)) = read.kind else {
            return false;
        };
        let Some(put) = puts.get(&value) else {
            return true;
        };
        read.ret < put.call
            || answered_puts.iter().any(|other| {
                other.kind != put.kind && put.ret < other.call && other.ret < read.call
            })
    })
}

struct Search<'a> {
    ops: &'a [Op],
    words: &'a [u128],
    done: Vec<bool>,
    set: u128,
    /// Answered operations not yet linearized, by answer time.
    pending: BTreeSet<(u64, usize)>,
    visited: HashSet<(u128, Option<u32>)>,
}

impl Search<'_> {
    /// `Some(found)`, or `None` once the budget is spent.
    fn run(&mut self, state: Option<u32>) -> Option<bool> {
        let Some(&(first_ret, _)) = self.pending.first() else {
            return Some(true);
        };
        if !self.visited.insert((self.set, state)) {
            return Some(false);
        }
        if self.visited.len() > SEARCH_BUDGET {
            return None;
        }
        // The operations that can come next: sent before the earliest
        // answer among those left.
        for i in 0..self.ops.len() {
            let op = &self.ops[i];
            if op.call >= first_ret {
                break;
            }
            if self.done[i] {
                continue;
            }
            let Some(next) = step(state, &op.kind) else {
                continue;
            };
            self.done[i] = true;
            self.set ^= self.words[i];
            if op.ret != u64::MAX {
                self.pending.remove(&(op.ret, i));
            }
            let found = self.run(next);
            self.done[i] = false;
            self.set ^= self.words[i];
            if op.ret != u64::MAX {
                self.pending.insert((op.ret, i));
            }
            if found != Some(false) {
                return found;
            }
        }
        Some(false)
    }
}

/// The operations sent before `time`, with those still running then left
/// without an answer: a linearizable history stays linearizable cut there.
fn prefix(ops: &[Op], time: u64) -> Vec<Op> {
    ops.iter()
        .filter(|op| op.call < time)
        .map(|op| Op {
            ret: if op.ret < time { op.ret } else { u64::MAX },
            ..op.clone()
        })
        .collect()
}

/// The end of the shortest prefix of `ops` that is not linearizable: the
/// operations around the first violation.
fn explain(ops: &[Op]) -> Vec<Op> {
    let (mut good, mut bad) = (0, ops.iter().map(|op| op.call).max().unwrap_or(0) + 1);
    while bad - good > 1 {
        let middle = good + (bad - good) / 2;
        if check(&prefix(ops, middle)) == Verdict::Linearizable {
            good = middle;
        } else {
            bad = middle;
        }
    }
    let mut shown = prefix(ops, bad);
    shown.sort_by_key(|op| op.call);
    let skip = shown.len().saturating_sub(30);
    shown.split_off(skip)
}

/// The checker runs in a thread with a large stack: it recurses once per
/// operation.
fn check_in_thread(ops: Vec<Op>) -> (Verdict, Vec<Op>) {
    std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(move || match check(&ops) {
            Verdict::NotLinearizable => (Verdict::NotLinearizable, explain(&ops)),
            verdict => (verdict, Vec::new()),
        })
        .unwrap()
        .join()
        .unwrap()
}

#[derive(Default)]
struct History {
    /// Operations of each key.
    ops: Mutex<HashMap<usize, Vec<Op>>>,
}

#[derive(Default, Debug)]
struct Counts {
    ok: usize,
    unknown: usize,
    not_applied: usize,
    failed_reads: usize,
}

fn record(history: &History, key: usize, op: Op) {
    history.ops.lock().unwrap().entry(key).or_default().push(op);
}

/// Runs one operation of client `client` and records it.
/// What the clients share.
struct Workload {
    client: reqwest::Client,
    urls: Vec<String>,
    start: Instant,
    history: Arc<History>,
    counts: Mutex<Counts>,
    /// The coordinator believed to lead.
    leader: AtomicUsize,
}

/// Runs operation `n` of client `client_id` and records it.
async fn operate(workload: &Workload, client_id: usize, n: u32) {
    let Workload {
        client,
        urls,
        start,
        history,
        counts,
        leader,
    } = workload;
    let start = *start;
    let key = rand::random::<usize>() % KEYS;
    let choice = rand::random::<u8>() % 10;
    // Writes go to the coordinator believed to lead, reads to any.
    let target = if choice < 5 {
        leader.load(Ordering::SeqCst) % urls.len()
    } else {
        rand::random::<usize>() % urls.len()
    };
    let url = format!("{}/lin-{}", urls[target], key);
    let now = || start.elapsed().as_micros() as u64;
    let call = now();
    // Values are unique: client id in the high bits, its counter below.
    let value = ((client_id as u32) << 20) | n;
    let (kind, answered) = if choice < 4 {
        let answer = client
            .put(&url)
            .timeout(OPERATION_TIMEOUT)
            .body(value.to_string())
            .send()
            .await;
        match outcome(answer).await {
            Outcome::Done => (Kind::Put(value), true),
            Outcome::NotApplied(hint) => return not_applied(counts, leader, target, hint).await,
            Outcome::Unknown => (Kind::Put(value), false),
        }
    } else if choice < 5 {
        let answer = client.delete(&url).timeout(OPERATION_TIMEOUT).send().await;
        match outcome(answer).await {
            Outcome::Done => (Kind::Delete, true),
            Outcome::NotApplied(hint) => return not_applied(counts, leader, target, hint).await,
            Outcome::Unknown => (Kind::Delete, false),
        }
    } else {
        let answer = client.get(&url).timeout(OPERATION_TIMEOUT).send().await;
        let read = match answer {
            Ok(r) if r.status() == StatusCode::NOT_FOUND => Some(None),
            Ok(r) if r.status().is_success() => match r.text().await {
                Ok(body) => Some(Some(
                    body.parse::<u32>()
                        .unwrap_or_else(|_| panic!("unexpected value {:?}", body)),
                )),
                Err(_) => None,
            },
            _ => None,
        };
        match read {
            Some(value) => (Kind::Get(value), true),
            None => {
                counts.lock().unwrap().failed_reads += 1;
                tokio::time::sleep(RETRY_PAUSE).await;
                return;
            }
        }
    };
    let ret = if answered { now() } else { u64::MAX };
    {
        let mut counts = counts.lock().unwrap();
        if answered {
            counts.ok += 1;
        } else {
            counts.unknown += 1;
        }
    }
    record(history, key, Op { call, ret, kind });
}

enum Outcome {
    Done,
    /// Refused before the metadata was proposed: the coordinator was not the
    /// leader (it may name the leader), saw no live volume or could not write
    /// to the volumes, or the connection was refused.
    NotApplied(Option<usize>),
    Unknown,
}

async fn outcome(answer: reqwest::Result<reqwest::Response>) -> Outcome {
    match answer {
        Ok(response) if response.status().is_success() => Outcome::Done,
        Ok(response)
            if response.status() == StatusCode::SERVICE_UNAVAILABLE
                || response.status() == StatusCode::BAD_GATEWAY =>
        {
            let hint = response
                .headers()
                .get("x-minikv-leader")
                .and_then(|value| value.to_str().ok())
                .and_then(|id| id.strip_prefix("coord-"))
                .and_then(|index| index.parse().ok());
            let body = response.text().await.unwrap_or_default();
            // A failed prepare or commit on the volumes is undone before the
            // metadata is proposed.
            let refused = [
                "is not the leader",
                "no leader is elected",
                "no live volume",
                "prepare failed",
                "commit failed",
            ];
            if refused.iter().any(|reason| body.contains(reason)) {
                Outcome::NotApplied(hint)
            } else {
                Outcome::Unknown
            }
        }
        Err(e) if e.is_connect() => Outcome::NotApplied(None),
        _ => Outcome::Unknown,
    }
}

/// Counts a refused write, and moves `leader` to the leader named in the
/// refusal, or else to the next coordinator.
async fn not_applied(
    counts: &Mutex<Counts>,
    leader: &AtomicUsize,
    target: usize,
    hint: Option<usize>,
) {
    counts.lock().unwrap().not_applied += 1;
    let next = hint.unwrap_or(target + 1);
    let _ = leader.compare_exchange(target, next, Ordering::SeqCst, Ordering::SeqCst);
    tokio::time::sleep(if hint.is_some() { PAUSE } else { RETRY_PAUSE }).await;
}

#[derive(Debug)]
enum Fault {
    KillLeader,
    PauseLeader,
    KillFollower,
    KillVolume,
}

/// Injects one fault after another until `stop` is set, and leaves every
/// node running.
async fn inject_faults(
    cluster: &Arc<Mutex<RaftCluster>>,
    stop: &AtomicBool,
    start: Instant,
    history: &Arc<History>,
) -> Vec<String> {
    let faults = [
        Fault::KillLeader,
        Fault::PauseLeader,
        Fault::KillFollower,
        Fault::KillVolume,
    ];
    let mut done = Vec::new();
    let mut round = 0;
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let fault = &faults[round % faults.len()];
        round += 1;
        let leaders = {
            let snapshot = cluster_view(cluster);
            snapshot.leaders().await
        };
        let Some(&leader) = leaders.first() else {
            continue;
        };
        let follower = (leader + 1 + rand::random::<usize>() % (COORDINATORS - 1)) % COORDINATORS;
        let volume = rand::random::<usize>() % VOLUMES;
        {
            let mut cluster = cluster.lock().unwrap();
            match fault {
                Fault::KillLeader => cluster.coordinators[leader].stop(),
                Fault::PauseLeader => cluster.coordinators[leader].signal("STOP"),
                Fault::KillFollower => cluster.coordinators[follower].stop(),
                Fault::KillVolume => cluster.volumes[volume].stop(),
            }
        }
        done.push(format!("{:?}", fault));
        tokio::time::sleep(Duration::from_millis(1500 + rand::random::<u64>() % 1500)).await;
        let index = match fault {
            Fault::KillLeader | Fault::PauseLeader => Some(leader),
            Fault::KillFollower => Some(follower),
            Fault::KillVolume => None,
        };
        let view = cluster_view(cluster);
        // Reads sent to the frozen leader wait in its socket, and are the
        // first requests it serves when it wakes up, maybe before it learns
        // that another coordinator leads now.
        let queued: Vec<_> = match (fault, index) {
            (Fault::PauseLeader, Some(index)) => (0..KEYS)
                .map(|key| {
                    let (client, url) = (view.client.clone(), view.urls[index].clone());
                    let history = history.clone();
                    tokio::spawn(async move {
                        read_key(&client, &[url], start, &history, &Mutex::default(), key).await
                    })
                })
                .collect(),
            _ => Vec::new(),
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        {
            let mut cluster = cluster.lock().unwrap();
            match fault {
                Fault::KillLeader => cluster.coordinators[leader].start_again(),
                Fault::PauseLeader => cluster.coordinators[leader].signal("CONT"),
                Fault::KillFollower => cluster.coordinators[follower].start_again(),
                Fault::KillVolume => cluster.volumes[volume].start_again(),
            }
        }
        for read in queued {
            read.await.unwrap();
        }
        // A coordinator that restarts may answer before it has caught up:
        // read from it for a second as soon as it listens.
        if let (Fault::KillLeader | Fault::KillFollower, Some(index)) = (fault, index) {
            let urls = [view.urls[index].clone()];
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut until = deadline;
            while Instant::now() < until {
                for key in 0..KEYS {
                    let reads = Mutex::new(Counts::default());
                    read_key(&view.client, &urls, start, history, &reads, key).await;
                    if reads.lock().unwrap().failed_reads == 0 && until == deadline {
                        until = Instant::now() + Duration::from_secs(1);
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    done
}

/// What the fault task needs to ask for the leader without holding the lock
/// across an await.
fn cluster_view(cluster: &Arc<Mutex<RaftCluster>>) -> View {
    let cluster = cluster.lock().unwrap();
    View {
        client: cluster.client.clone(),
        urls: cluster.coordinator_urls.clone(),
    }
}

struct View {
    client: reqwest::Client,
    urls: Vec<String>,
}

impl View {
    async fn leaders(&self) -> Vec<usize> {
        let mut leaders = Vec::new();
        for (index, url) in self.urls.iter().enumerate() {
            let status = self
                .client
                .get(format!("{}/admin/status", url))
                .timeout(Duration::from_secs(1))
                .send()
                .await;
            if let Ok(response) = status
                && let Ok(text) = response.text().await
                && let Ok(body) = serde_json::from_str::<serde_json::Value>(&text)
                && body["is_leader"] == serde_json::Value::Bool(true)
            {
                leaders.push(index);
            }
        }
        leaders
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operations_stay_linearizable_under_process_faults() {
    // Frequent snapshots, so that coordinators compact their log, and
    // install snapshots when they come back, while the faults go on.
    let cluster = RaftCluster::start_with(
        COORDINATORS,
        VOLUMES,
        REPLICAS,
        &["--snapshot-every", "200"],
    );
    cluster.wait_leader(VOLUMES as u64).await;
    let (client, urls) = (cluster.client.clone(), cluster.coordinator_urls.clone());
    let cluster = Arc::new(Mutex::new(cluster));

    let start = Instant::now();
    let history = Arc::new(History::default());
    let stop = Arc::new(AtomicBool::new(false));

    let workload = Arc::new(Workload {
        client: client.clone(),
        urls: urls.clone(),
        start,
        history: history.clone(),
        counts: Mutex::default(),
        leader: AtomicUsize::new(0),
    });
    let clients: Vec<_> = (0..CLIENTS)
        .map(|id| {
            let (workload, stop) = (workload.clone(), stop.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !stop.load(Ordering::SeqCst) {
                    n += 1;
                    operate(&workload, id, n).await;
                    tokio::time::sleep(PAUSE).await;
                }
            })
        })
        .collect();
    let faults = {
        let (cluster, stop, history) = (cluster.clone(), stop.clone(), history.clone());
        tokio::spawn(async move { inject_faults(&cluster, &stop, start, &history).await })
    };

    tokio::time::sleep(RUN).await;
    stop.store(true, Ordering::SeqCst);
    for client in clients {
        client.await.unwrap();
    }
    let faults = faults.await.unwrap();

    // With every node back, one read of each key ends its history.
    let final_counts = Mutex::new(Counts::default());
    let deadline = Instant::now() + Duration::from_secs(30);
    for key in 0..KEYS {
        loop {
            let before = final_counts.lock().unwrap().failed_reads;
            read_key(&client, &urls, start, &history, &final_counts, key).await;
            if final_counts.lock().unwrap().failed_reads == before {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "key {} unreadable after the run",
                key
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    let counts = workload.counts.lock().unwrap();
    eprintln!(
        "faults: {:?}; operations answered: {}, without a clear answer: {}, refused: {}, \
         reads without answer: {}",
        faults, counts.ok, counts.unknown, counts.not_applied, counts.failed_reads
    );
    assert!(faults.len() >= 8, "only {} faults injected", faults.len());
    let logs: Vec<String> = cluster
        .lock()
        .unwrap()
        .coordinators
        .iter()
        .map(support::Process::log)
        .collect();
    let installed = logs
        .iter()
        .map(|log| log.matches("installed a snapshot").count())
        .sum::<usize>();
    eprintln!("snapshots installed: {}", installed);
    assert!(
        logs.iter()
            .all(|log| log.contains("compacted its Raft log")),
        "a coordinator never compacted its log"
    );
    assert!(counts.ok >= 200, "only {} operations answered", counts.ok);

    let ops = std::mem::take(&mut *history.ops.lock().unwrap());
    for (key, ops) in ops {
        let count = ops.len();
        let (verdict, around) = check_in_thread(ops);
        assert_eq!(
            verdict,
            Verdict::Linearizable,
            "key lin-{}: {} operations; the shortest prefix that is not linearizable \
             ends with\n{:#?}",
            key,
            count,
            around
        );
    }
}

/// Reads `key` once from one of `urls`, and records the read if it got an
/// answer.
async fn read_key(
    client: &reqwest::Client,
    urls: &[String],
    start: Instant,
    history: &History,
    counts: &Mutex<Counts>,
    key: usize,
) {
    let call = start.elapsed().as_micros() as u64;
    let url = format!("{}/lin-{}", urls[rand::random::<usize>() % urls.len()], key);
    let answer = client.get(&url).timeout(OPERATION_TIMEOUT).send().await;
    let value = match answer {
        Ok(r) if r.status() == StatusCode::NOT_FOUND => Some(None),
        Ok(r) if r.status().is_success() => r.text().await.ok().map(|b| b.parse::<u32>().ok()),
        _ => None,
    };
    match value {
        Some(value) => {
            let ret = start.elapsed().as_micros() as u64;
            record(
                history,
                key,
                Op {
                    call,
                    ret,
                    kind: Kind::Get(value),
                },
            );
        }
        None => counts.lock().unwrap().failed_reads += 1,
    }
}

fn op(call: u64, ret: u64, kind: Kind) -> Op {
    Op { call, ret, kind }
}

#[test]
fn the_checker_accepts_overlapping_operations_in_some_order() {
    let ops = vec![
        op(0, 10, Kind::Put(1)),
        op(5, 15, Kind::Put(2)),
        op(12, 20, Kind::Get(Some(1))),
        op(21, 30, Kind::Get(Some(1))),
    ];
    assert_eq!(check(&ops), Verdict::Linearizable);
}

#[test]
fn the_checker_refuses_a_stale_read() {
    let ops = vec![
        op(0, 10, Kind::Put(1)),
        op(11, 20, Kind::Put(2)),
        op(21, 30, Kind::Get(Some(1))),
    ];
    assert_eq!(check(&ops), Verdict::NotLinearizable);
}

#[test]
fn the_checker_refuses_a_value_read_back_after_a_later_read_missed_it() {
    let ops = vec![
        op(0, 10, Kind::Put(1)),
        op(11, 20, Kind::Delete),
        op(21, 30, Kind::Get(None)),
        op(31, 40, Kind::Get(Some(1))),
    ];
    assert_eq!(check(&ops), Verdict::NotLinearizable);
}

#[test]
fn the_checker_lets_an_unanswered_write_take_effect_late_or_never() {
    let late = vec![
        op(0, u64::MAX, Kind::Put(1)),
        op(5, 10, Kind::Get(None)),
        op(20, 30, Kind::Get(Some(1))),
    ];
    assert_eq!(check(&late), Verdict::Linearizable);

    let never = vec![op(0, u64::MAX, Kind::Put(1)), op(20, 30, Kind::Get(None))];
    assert_eq!(check(&never), Verdict::Linearizable);

    let undone = vec![
        op(0, u64::MAX, Kind::Put(1)),
        op(20, 30, Kind::Get(Some(1))),
        op(31, 40, Kind::Get(None)),
    ];
    assert_eq!(check(&undone), Verdict::NotLinearizable);
}

#[test]
fn the_checker_refuses_a_read_of_a_value_never_written() {
    let ops = vec![op(0, 10, Kind::Put(1)), op(11, 20, Kind::Get(Some(7)))];
    assert_eq!(check(&ops), Verdict::NotLinearizable);
}

#[test]
fn the_quick_check_refuses_a_read_of_an_overwritten_value() {
    let ops = vec![
        op(0, 10, Kind::Put(1)),
        op(11, 20, Kind::Put(2)),
        op(0, u64::MAX, Kind::Put(3)),
        op(21, 30, Kind::Get(Some(1))),
    ];
    assert!(has_stale_read(&ops));
    let overlapping = vec![
        op(0, 10, Kind::Put(1)),
        op(5, 20, Kind::Put(2)),
        op(21, 30, Kind::Get(Some(1))),
    ];
    assert!(!has_stale_read(&overlapping));
}
