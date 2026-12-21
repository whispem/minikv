use crate::common::Result;
use crate::common::raft::{
    AppendRequest, AppendResponse, LogEntry, SnapshotChunk, VoteRequest, VoteResponse,
};
use crate::common::sync::lock;
use crate::coordinator::raft_log::RaftLog;
use crate::coordinator::raft_rpc_client::{self, PeerClient};
use crate::coordinator::raft_storage::{HardState, RaftStorage};
use futures_util::future::join_all;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio::time::MissedTickBehavior;

const MAX_BATCH: usize = 256;
const PROPOSE_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_millis(20);
const TICK: Duration = Duration::from_millis(10);
/// Applied entries after which the log is compacted, by default.
pub const SNAPSHOT_EVERY: u64 = 10_000;
/// Applied entries kept in the log after a compaction, at most, so that a
/// follower a little behind still gets entries rather than a whole snapshot.
const KEEP_AFTER_SNAPSHOT: u64 = 1_000;
/// Size of the parts of a snapshot sent to a follower.
const SNAPSHOT_CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaftRole {
    Follower,
    Candidate,
    Leader,
}

impl std::fmt::Display for RaftRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RaftRole::Follower => write!(f, "follower"),
            RaftRole::Candidate => write!(f, "candidate"),
            RaftRole::Leader => write!(f, "leader"),
        }
    }
}

/// What the Raft log drives: the metadata store, in a coordinator.
pub trait StateMachine: Send + Sync {
    /// Applies committed entry `index` of term `term`; `data` is empty for
    /// the first entry of a leader.
    fn apply(&self, index: u64, term: u64, data: &[u8]) -> Result<()>;
    /// The index and term of the last entry applied, as recorded with the
    /// state.
    fn applied(&self) -> Result<(u64, u64)>;
    /// Makes the state applied so far durable.
    fn sync(&self) -> Result<()>;
    /// The whole state, with the entry it reflects.
    fn snapshot(&self) -> Result<Snapshot>;
    /// Replaces the whole state with `snapshot`, durably.
    fn install(&self, snapshot: &Snapshot) -> Result<()>;
}

/// The state of a state machine after entry `index` of term `term`.
pub struct Snapshot {
    pub index: u64,
    pub term: u64,
    pub data: Vec<u8>,
}

/// A snapshot being received from the leader.
struct Incoming {
    index: u64,
    term: u64,
    data: Vec<u8>,
}

enum Replication {
    Idle,
    Unreachable,
    UpToDate,
    More,
}

struct Volatile {
    role: RaftRole,
    term: u64,
    voted_for: Option<String>,
    leader_id: Option<String>,
    commit_index: u64,
    last_applied: u64,
    next_index: HashMap<String, u64>,
    match_index: HashMap<String, u64>,
    last_ack: HashMap<String, Instant>,
    last_contact: Instant,
    election_timeout: Duration,
}

pub struct RaftNode {
    node_id: String,
    peers: Mutex<Vec<String>>,
    state: Mutex<Volatile>,
    log: Mutex<RaftLog>,
    storage: Mutex<Option<RaftStorage>>,
    clients: Mutex<HashMap<String, PeerClient>>,
    state_machine: Mutex<Option<Arc<dyn StateMachine>>>,
    incoming: Mutex<Option<Incoming>>,
    snapshot_every: AtomicU64,
    apply_lock: Mutex<()>,
    applied: watch::Sender<u64>,
    replicate_signal: Notify,
    ack_signal: Notify,
    leader_hint: Mutex<Option<String>>,
    /// Set once the node stops, with the reason: see [`RaftNode::halted`].
    halted: watch::Sender<Option<String>>,
    election_ms: u64,
    heartbeat: Duration,
}

fn random_timeout(base_ms: u64) -> Duration {
    Duration::from_millis(base_ms + rand::random::<u64>() % base_ms)
}

fn majority(cluster_size: usize) -> usize {
    cluster_size / 2 + 1
}

fn last_log_info(log: &RaftLog) -> (u64, u64) {
    (log.last_index(), log.last_term())
}

impl RaftNode {
    pub fn new(node_id: String) -> Self {
        Self::build(
            node_id,
            Vec::new(),
            None,
            HardState::default(),
            RaftLog::default(),
            300,
            50,
        )
    }

    pub fn with_config(
        node_id: String,
        peers: Vec<String>,
        storage_dir: Option<PathBuf>,
        election_timeout_ms: u64,
        heartbeat_interval_ms: u64,
    ) -> Result<Self> {
        let peers = peers
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(raft_rpc_client::normalize_addr)
            .collect();
        let (storage, hard_state, log) = match storage_dir {
            Some(dir) => {
                let (storage, hard_state, log) = RaftStorage::open(&dir)?;
                (Some(storage), hard_state, log)
            }
            None => (None, HardState::default(), RaftLog::default()),
        };
        if log.last_index() > 0 || hard_state.term > 0 {
            tracing::info!(
                "Raft state restored: term {}, snapshot at entry {}, {} log entries after it",
                hard_state.term,
                log.base_index(),
                log.entries().len()
            );
        }
        Ok(Self::build(
            node_id,
            peers,
            storage,
            hard_state,
            log,
            election_timeout_ms,
            heartbeat_interval_ms,
        ))
    }

    fn build(
        node_id: String,
        peers: Vec<String>,
        storage: Option<RaftStorage>,
        hard_state: HardState,
        log: RaftLog,
        election_ms: u64,
        heartbeat_ms: u64,
    ) -> Self {
        let election_ms = election_ms.max(10);
        let (applied, _) = watch::channel(0);
        let (halted, _) = watch::channel(None);
        Self {
            node_id,
            peers: Mutex::new(peers),
            state: Mutex::new(Volatile {
                role: RaftRole::Follower,
                term: hard_state.term,
                voted_for: hard_state.voted_for,
                leader_id: None,
                commit_index: 0,
                last_applied: 0,
                next_index: HashMap::new(),
                match_index: HashMap::new(),
                last_ack: HashMap::new(),
                last_contact: Instant::now(),
                election_timeout: random_timeout(election_ms),
            }),
            log: Mutex::new(log),
            storage: Mutex::new(storage),
            clients: Mutex::new(HashMap::new()),
            state_machine: Mutex::new(None),
            incoming: Mutex::new(None),
            snapshot_every: AtomicU64::new(SNAPSHOT_EVERY),
            apply_lock: Mutex::new(()),
            applied,
            replicate_signal: Notify::new(),
            ack_signal: Notify::new(),
            leader_hint: Mutex::new(None),
            halted,
            election_ms,
            heartbeat: Duration::from_millis(heartbeat_ms.max(1)),
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn get_peers(&self) -> Vec<String> {
        lock(&self.peers).clone()
    }

    pub fn is_leader(&self) -> bool {
        lock(&self.state).role == RaftRole::Leader
    }

    pub fn get_role(&self) -> RaftRole {
        lock(&self.state).role
    }

    pub fn get_term(&self) -> u64 {
        lock(&self.state).term
    }

    pub fn get_leader(&self) -> Option<String> {
        lock(&self.state).leader_id.clone()
    }

    pub fn commit_index(&self) -> u64 {
        lock(&self.state).commit_index
    }

    pub fn last_applied(&self) -> u64 {
        lock(&self.state).last_applied
    }

    /// The index of the last entry in the log.
    pub fn last_log_index(&self) -> u64 {
        lock(&self.log).last_index()
    }

    /// The index of the last entry in the snapshot, 0 if the log was never
    /// compacted.
    pub fn snapshot_index(&self) -> u64 {
        lock(&self.log).base_index()
    }

    /// Compacts the log once `every` entries were applied after the last
    /// snapshot.
    pub fn set_snapshot_every(&self, every: u64) {
        self.snapshot_every.store(every.max(1), Ordering::Relaxed);
    }

    /// Stops the node: it votes, appends, proposes and applies no more, and
    /// [`RaftNode::halted`] returns. A node that could not write its log or
    /// state to disk, or apply a committed entry, cannot go on safely: it
    /// stops, and its process restarts from what is on disk.
    fn halt(&self, reason: String) {
        tracing::error!("Raft node {} stops: {}", self.node_id, reason);
        self.halted.send_if_modified(|halted| {
            if halted.is_none() {
                *halted = Some(reason);
                true
            } else {
                false
            }
        });
        let mut st = lock(&self.state);
        st.role = RaftRole::Follower;
        st.leader_id = None;
    }

    fn is_halted(&self) -> bool {
        self.halted.borrow().is_some()
    }

    /// Waits until the node stops, and returns why.
    pub async fn halted(&self) -> String {
        let mut halted = self.halted.subscribe();
        loop {
            if let Some(reason) = halted.borrow_and_update().clone() {
                return reason;
            }
            if halted.changed().await.is_err() {
                return "the Raft node was dropped".to_string();
            }
        }
    }

    /// Connects the state machine, before the Raft tasks start. The node
    /// resumes after the last entry that the state machine applied.
    pub fn set_state_machine(&self, machine: Arc<dyn StateMachine>) -> Result<()> {
        let (index, term) = machine.applied()?;
        {
            let mut st = lock(&self.state);
            let mut log = lock(&self.log);
            if index < log.base_index() {
                return Err(crate::Error::Raft(format!(
                    "the metadata store is at entry {}, before the snapshot of the Raft \
                     log at entry {}: it lost writes",
                    index,
                    log.base_index()
                )));
            }
            // The state machine only holds committed entries. A log that does
            // not reach them, or holds another entry there, is replaced by
            // that state.
            if index > 0 && log.term(index) != Some(term) {
                if let Some(storage) = lock(&self.storage).as_mut() {
                    storage.compact(index, term, &[])?;
                }
                log.reset(index, term);
            }
            st.last_applied = index;
            st.commit_index = st.commit_index.max(index);
        }
        *lock(&self.state_machine) = Some(machine);
        self.applied.send_replace(index);
        Ok(())
    }

    pub fn become_leader(&self) {
        let peers = self.get_peers();
        let mut st = lock(&self.state);
        let last_index = lock(&self.log).last_index();
        self.init_leader(&mut st, &peers, last_index);
    }

    pub fn step_down(&self, new_term: u64, leader_id: Option<String>) {
        let mut st = lock(&self.state);
        if Self::become_follower(&mut st, new_term, leader_id)
            && let Err(e) = self.persist_state(&st)
        {
            tracing::error!("Cannot persist raft state: {}", e);
        }
        st.last_contact = Instant::now();
    }

    pub fn handle_request_vote(&self, req: VoteRequest) -> VoteResponse {
        let mut st = lock(&self.state);
        if self.is_halted() {
            return VoteResponse {
                term: st.term,
                vote_granted: false,
            };
        }
        let mut dirty = false;
        if req.term > st.term {
            Self::become_follower(&mut st, req.term, None);
            dirty = true;
        }
        let mut granted = false;
        if req.term == st.term {
            let (last_index, last_term) = last_log_info(&lock(&self.log));
            let up_to_date = req.last_log_term > last_term
                || (req.last_log_term == last_term && req.last_log_index >= last_index);
            let available = match &st.voted_for {
                None => true,
                Some(candidate) => candidate == &req.candidate_id,
            };
            if available && up_to_date {
                dirty |= st.voted_for.is_none();
                st.voted_for = Some(req.candidate_id.clone());
                st.last_contact = Instant::now();
                granted = true;
            }
        }
        if dirty && let Err(e) = self.persist_state(&st) {
            tracing::error!("Cannot persist raft state, vote refused: {}", e);
            granted = false;
        }
        VoteResponse {
            term: st.term,
            vote_granted: granted,
        }
    }

    pub fn handle_append_entries(&self, req: AppendRequest) -> AppendResponse {
        let (response, needs_apply) = self.append_locked(req);
        if needs_apply {
            self.apply_committed();
        }
        response
    }

    fn append_locked(&self, req: AppendRequest) -> (AppendResponse, bool) {
        let mut st = lock(&self.state);
        let reject = |term: u64, conflict_index: u64| AppendResponse {
            term,
            success: false,
            conflict_index,
        };
        if req.term < st.term || self.is_halted() {
            return (reject(st.term, 0), false);
        }
        if (req.term > st.term || st.role != RaftRole::Follower)
            && Self::become_follower(&mut st, req.term, None)
            && let Err(e) = self.persist_state(&st)
        {
            tracing::error!("Cannot persist raft state: {}", e);
            return (reject(st.term, 0), false);
        }
        st.leader_id = Some(req.leader_id.clone());
        st.last_contact = Instant::now();

        let mut log = lock(&self.log);
        let last_index = log.last_index();
        if req.prev_log_index > last_index {
            return (reject(st.term, last_index + 1), false);
        }
        // Entries up to the base are in the snapshot: committed, so the same
        // as the leader's.
        if req.prev_log_index > log.base_index() {
            let local_term = log.term(req.prev_log_index).unwrap_or(0);
            if local_term != req.prev_log_term {
                let mut first = req.prev_log_index;
                while first > log.base_index() + 1 && log.term(first - 1) == Some(local_term) {
                    first -= 1;
                }
                return (reject(st.term, first), false);
            }
        }

        let last_new = req.prev_log_index + req.entries.len() as u64;
        let mut fresh = Vec::new();
        for (offset, entry) in req.entries.into_iter().enumerate() {
            let index = req.prev_log_index + 1 + offset as u64;
            if index <= log.base_index() {
                continue;
            }
            if fresh.is_empty() && index <= log.last_index() {
                if log.term(index) == Some(entry.term) {
                    continue;
                }
                if let Err(e) = self.persist_truncate(index) {
                    tracing::error!("Cannot truncate raft log: {}", e);
                    return (reject(st.term, 0), false);
                }
                log.truncate_from(index);
            }
            fresh.push(LogEntry {
                term: entry.term,
                index,
                data: entry.data,
            });
        }
        if !fresh.is_empty() {
            if let Err(e) = self.persist_append(&fresh) {
                tracing::error!("Cannot append to raft log: {}", e);
                return (reject(st.term, 0), false);
            }
            log.extend(fresh);
        }

        let target = req.leader_commit.min(last_new);
        if target > st.commit_index {
            st.commit_index = target;
        }
        let response = AppendResponse {
            term: st.term,
            success: true,
            conflict_index: 0,
        };
        (response, st.commit_index > st.last_applied)
    }

    pub async fn propose(&self, data: Vec<u8>) -> Result<u64> {
        let (index, term) = {
            let st = lock(&self.state);
            if self.is_halted() {
                return Err(crate::Error::Raft("this coordinator stopped".to_string()));
            }
            if st.role != RaftRole::Leader {
                return Err(crate::Error::NotLeader(
                    st.leader_id
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                ));
            }
            let mut log = lock(&self.log);
            let entry = LogEntry {
                term: st.term,
                index: log.last_index() + 1,
                data,
            };
            self.persist_append(std::slice::from_ref(&entry))?;
            let position = (entry.index, entry.term);
            log.push(entry);
            position
        };
        self.replicate_signal.notify_waiters();
        self.advance_commit();
        self.apply_committed();
        self.wait_applied(index, term).await
    }

    pub async fn replicate(&self, data: Vec<u8>) -> Result<()> {
        self.propose(data).await.map(|_| ())
    }

    async fn wait_applied(&self, index: u64, term: u64) -> Result<u64> {
        self.wait_applied_index(index, Instant::now() + PROPOSE_TIMEOUT)
            .await?;
        let log = lock(&self.log);
        match log.term(index) {
            Some(found) if found == term => Ok(index),
            Some(_) => Err(crate::Error::Raft(
                "entry was replaced by another leader".to_string(),
            )),
            None => Err(crate::Error::Raft(
                "entry was compacted before its term could be checked".to_string(),
            )),
        }
    }

    async fn wait_applied_index(&self, index: u64, deadline: Instant) -> Result<()> {
        let mut applied = self.applied.subscribe();
        let reached = async {
            loop {
                if *applied.borrow_and_update() >= index {
                    return true;
                }
                if applied.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::select! {
            reached = tokio::time::timeout_at(deadline.into(), reached) => match reached {
                Ok(true) => Ok(()),
                _ => Err(crate::Error::ConsensusTimeout),
            },
            reason = self.halted() => Err(crate::Error::Raft(reason)),
        }
    }

    pub async fn read_index(&self) -> Result<u64> {
        let started = Instant::now();
        let deadline = started + READ_TIMEOUT;
        let peers = self.get_peers();
        let needed = majority(peers.len() + 1);
        loop {
            let acked = self.ack_signal.notified();
            let confirmed = {
                let st = lock(&self.state);
                if st.role != RaftRole::Leader {
                    return Err(crate::Error::NotLeader(
                        st.leader_id
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string()),
                    ));
                }
                let log = lock(&self.log);
                let committed_in_term =
                    st.commit_index > 0 && log.term(st.commit_index) == Some(st.term);
                let acks = 1 + peers
                    .iter()
                    .filter(|p| st.last_ack.get(*p).is_some_and(|at| *at >= started))
                    .count();
                (committed_in_term && acks >= needed).then_some(st.commit_index)
            };
            if let Some(index) = confirmed {
                return Ok(index);
            }
            if Instant::now() >= deadline {
                return Err(crate::Error::ConsensusTimeout);
            }
            self.replicate_signal.notify_waiters();
            let wake_up = (Instant::now() + self.heartbeat).min(deadline);
            let _ = tokio::time::timeout_at(wake_up.into(), acked).await;
        }
    }

    pub async fn read_barrier(&self) -> Result<()> {
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            let attempt = if self.is_leader() {
                self.read_index().await
            } else {
                self.remote_read_index().await
            };
            match attempt {
                Ok(index) => return self.wait_applied_index(index, deadline).await,
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(RETRY_INTERVAL).await,
            }
        }
    }

    async fn remote_read_index(&self) -> Result<u64> {
        let hint = lock(&self.leader_hint).clone();
        if let Some(peer) = hint
            && let Some(index) = self.ask_read_index(&peer).await
        {
            return Ok(index);
        }
        let peers = self.get_peers();
        let answers = join_all(peers.iter().map(|peer| async move {
            self.ask_read_index(peer)
                .await
                .map(|index| (peer.clone(), index))
        }))
        .await;
        match answers.into_iter().flatten().next() {
            Some((peer, index)) => {
                *lock(&self.leader_hint) = Some(peer);
                Ok(index)
            }
            None => Err(crate::Error::NotLeader(
                self.get_leader().unwrap_or_else(|| "unknown".to_string()),
            )),
        }
    }

    async fn ask_read_index(&self, peer: &str) -> Option<u64> {
        let mut client = self.client_for(peer)?;
        let response = raft_rpc_client::read_index(&mut client).await.ok()?;
        response.is_leader.then_some(response.read_index)
    }

    fn become_follower(st: &mut Volatile, term: u64, leader_id: Option<String>) -> bool {
        let term_changed = term > st.term;
        if term_changed {
            st.term = term;
            st.voted_for = None;
        }
        st.role = RaftRole::Follower;
        st.leader_id = leader_id;
        st.next_index.clear();
        st.match_index.clear();
        st.last_ack.clear();
        term_changed
    }

    fn init_leader(&self, st: &mut Volatile, peers: &[String], last_index: u64) {
        let now = Instant::now();
        st.role = RaftRole::Leader;
        st.leader_id = Some(self.node_id.clone());
        st.next_index = peers.iter().map(|p| (p.clone(), last_index + 1)).collect();
        st.match_index = peers.iter().map(|p| (p.clone(), 0)).collect();
        st.last_ack = peers.iter().map(|p| (p.clone(), now)).collect();
    }

    // A failed write, and above all a failed fsync, leaves the file in a
    // state that the node cannot know: it stops rather than retry. The caller
    // still answers the request in progress with a refusal.
    fn persist_state(&self, st: &Volatile) -> Result<()> {
        let result = match lock(&self.storage).as_ref() {
            Some(storage) => storage.save_state(&HardState {
                term: st.term,
                voted_for: st.voted_for.clone(),
            }),
            None => Ok(()),
        };
        result.inspect_err(|e| self.halt_async(format!("cannot write the Raft state: {}", e)))
    }

    fn persist_append(&self, entries: &[LogEntry]) -> Result<()> {
        let result = match lock(&self.storage).as_mut() {
            Some(storage) => storage.append(entries),
            None => Ok(()),
        };
        result.inspect_err(|e| self.halt_async(format!("cannot append to the Raft log: {}", e)))
    }

    fn persist_truncate(&self, index: u64) -> Result<()> {
        let result = match lock(&self.storage).as_mut() {
            Some(storage) => storage.truncate_from(index),
            None => Ok(()),
        };
        result.inspect_err(|e| self.halt_async(format!("cannot truncate the Raft log: {}", e)))
    }

    /// [`RaftNode::halt`] for callers that hold the state lock: it marks the
    /// node halted now, and a follower state is set by the next holder.
    fn halt_async(&self, reason: String) {
        tracing::error!("Raft node {} stops: {}", self.node_id, reason);
        self.halted.send_if_modified(|halted| {
            if halted.is_none() {
                *halted = Some(reason);
                true
            } else {
                false
            }
        });
    }

    fn apply_committed(&self) {
        let _serial = lock(&self.apply_lock);
        loop {
            let (from, to) = {
                let st = lock(&self.state);
                (st.last_applied, st.commit_index)
            };
            if from >= to {
                break;
            }
            let batch = lock(&self.log).slice(from + 1, to, MAX_BATCH);
            if batch.is_empty() {
                break;
            }
            let machine = lock(&self.state_machine).clone();
            let mut last = from;
            for entry in &batch {
                if self.is_halted() {
                    break;
                }
                if let Some(machine) = &machine
                    && let Err(e) = machine.apply(entry.index, entry.term, &entry.data)
                {
                    self.halt(format!("cannot apply Raft entry {}: {}", entry.index, e));
                    break;
                }
                last = entry.index;
            }
            if last == from {
                break;
            }
            lock(&self.state).last_applied = last;
            self.applied.send_replace(last);
        }
        self.compact_if_due();
    }

    /// Drops applied entries from the log once enough have piled up, keeping
    /// a tenth of them, at most [`KEEP_AFTER_SNAPSHOT`]. Called with the apply
    /// lock held, so that nothing is applied meanwhile.
    fn compact_if_due(&self) {
        let Some(machine) = lock(&self.state_machine).clone() else {
            return;
        };
        let applied = lock(&self.state).last_applied;
        let every = self.snapshot_every.load(Ordering::Relaxed);
        let keep = (every / 10).min(KEEP_AFTER_SNAPSHOT);
        let mut log = lock(&self.log);
        if applied < log.base_index() + every {
            return;
        }
        let index = applied - keep;
        let Some(term) = log.term(index) else {
            return;
        };
        let kept = log.slice(index + 1, log.last_index(), usize::MAX);
        let result = machine
            .sync()
            .and_then(|()| match lock(&self.storage).as_mut() {
                Some(storage) => storage.compact(index, term, &kept),
                None => Ok(()),
            });
        match result {
            Ok(()) => {
                log.compact(index, term);
                tracing::info!(
                    "{} compacted its Raft log up to entry {}",
                    self.node_id,
                    index
                );
            }
            Err(e) => self.halt_async(format!("cannot compact the Raft log: {}", e)),
        }
    }

    fn advance_commit(&self) {
        let peers = self.get_peers();
        let advanced = {
            let mut st = lock(&self.state);
            if st.role != RaftRole::Leader {
                return;
            }
            let log = lock(&self.log);
            let needed = majority(peers.len() + 1);
            let before = st.commit_index;
            let mut candidate = log.last_index();
            while candidate > st.commit_index {
                let entry_term = log.term(candidate).unwrap_or(0);
                if entry_term < st.term {
                    break;
                }
                let replicated = 1 + peers
                    .iter()
                    .filter(|p| st.match_index.get(*p).copied().unwrap_or(0) >= candidate)
                    .count();
                if replicated >= needed {
                    st.commit_index = candidate;
                    break;
                }
                candidate -= 1;
            }
            st.commit_index > before
        };
        if advanced && !peers.is_empty() {
            self.replicate_signal.notify_waiters();
        }
    }

    fn client_for(&self, peer: &str) -> Option<PeerClient> {
        let mut clients = lock(&self.clients);
        if let Some(client) = clients.get(peer) {
            return Some(client.clone());
        }
        match raft_rpc_client::lazy_client(peer) {
            Ok(client) => {
                clients.insert(peer.to_string(), client.clone());
                Some(client)
            }
            Err(e) => {
                tracing::error!("Invalid peer address {}: {}", peer, e);
                None
            }
        }
    }

    async fn run_election(&self) {
        if self.is_halted() {
            return;
        }
        let peers = self.get_peers();
        let request = {
            let mut st = lock(&self.state);
            st.term += 1;
            st.role = RaftRole::Candidate;
            st.voted_for = Some(self.node_id.clone());
            st.leader_id = None;
            st.last_contact = Instant::now();
            st.election_timeout = random_timeout(self.election_ms);
            if let Err(e) = self.persist_state(&st) {
                tracing::error!("Cannot persist raft state, election aborted: {}", e);
                st.role = RaftRole::Follower;
                return;
            }
            let (last_log_index, last_log_term) = last_log_info(&lock(&self.log));
            VoteRequest {
                term: st.term,
                candidate_id: self.node_id.clone(),
                last_log_index,
                last_log_term,
            }
        };
        tracing::debug!(
            "{} starts an election for term {}",
            self.node_id,
            request.term
        );

        let ballots = peers.iter().map(|peer| {
            let client = self.client_for(peer);
            let request = request.clone();
            async move {
                let mut client = client?;
                raft_rpc_client::request_vote(&mut client, &request)
                    .await
                    .ok()
            }
        });
        let responses = join_all(ballots).await;

        let mut votes = 1;
        let mut highest_term = request.term;
        for response in responses.into_iter().flatten() {
            highest_term = highest_term.max(response.term);
            if response.vote_granted && response.term == request.term {
                votes += 1;
            }
        }

        let mut st = lock(&self.state);
        if highest_term > st.term {
            Self::become_follower(&mut st, highest_term, None);
            if let Err(e) = self.persist_state(&st) {
                tracing::error!("Cannot persist raft state: {}", e);
            }
            return;
        }
        if st.term != request.term || st.role != RaftRole::Candidate {
            return;
        }
        if votes < majority(peers.len() + 1) {
            tracing::debug!(
                "{} got {} vote(s) for term {}, not enough",
                self.node_id,
                votes,
                request.term
            );
            return;
        }

        let mut log = lock(&self.log);
        self.init_leader(&mut st, &peers, log.last_index());
        let noop = LogEntry {
            term: st.term,
            index: log.last_index() + 1,
            data: Vec::new(),
        };
        if let Err(e) = self.persist_append(std::slice::from_ref(&noop)) {
            tracing::error!("Cannot append to raft log, giving up leadership: {}", e);
            let term = st.term;
            Self::become_follower(&mut st, term, None);
            return;
        }
        log.push(noop);
        drop(log);
        drop(st);

        tracing::info!(
            "{} elected leader for term {} with {} vote(s)",
            self.node_id,
            request.term,
            votes
        );
        self.replicate_signal.notify_waiters();
        self.advance_commit();
        self.apply_committed();
    }

    async fn replicate_to(&self, peer: &str, client: &mut PeerClient) -> Replication {
        let request = {
            let st = lock(&self.state);
            if st.role != RaftRole::Leader {
                return Replication::Idle;
            }
            let log = lock(&self.log);
            let last_index = log.last_index();
            let next = st
                .next_index
                .get(peer)
                .copied()
                .unwrap_or(last_index + 1)
                .clamp(1, last_index + 1);
            let prev_log_index = next - 1;
            // No term: the entries this follower needs are only in the
            // snapshot.
            log.term(prev_log_index).map(|prev_log_term| AppendRequest {
                term: st.term,
                leader_id: self.node_id.clone(),
                prev_log_index,
                prev_log_term,
                entries: log.slice(next, last_index, MAX_BATCH),
                leader_commit: st.commit_index,
            })
        };
        let Some(request) = request else {
            return self.send_snapshot(peer).await;
        };
        let sent_up_to = request.prev_log_index + request.entries.len() as u64;
        let sent_at = Instant::now();

        let response = match raft_rpc_client::append_entries(client, &request).await {
            Ok(response) => response,
            Err(e) => {
                tracing::trace!("AppendEntries to {} failed: {}", peer, e);
                return Replication::Unreachable;
            }
        };

        let outcome = {
            let mut st = lock(&self.state);
            if response.term > st.term {
                tracing::info!(
                    "{} steps down: {} is at term {}",
                    self.node_id,
                    peer,
                    response.term
                );
                Self::become_follower(&mut st, response.term, None);
                st.last_contact = Instant::now();
                if let Err(e) = self.persist_state(&st) {
                    tracing::error!("Cannot persist raft state: {}", e);
                }
                Replication::Idle
            } else if st.role != RaftRole::Leader || st.term != request.term {
                Replication::Idle
            } else {
                st.last_ack.insert(peer.to_string(), sent_at);
                if response.success {
                    let matched = st.match_index.entry(peer.to_string()).or_insert(0);
                    *matched = (*matched).max(sent_up_to);
                    let next = st.next_index.entry(peer.to_string()).or_insert(1);
                    *next = (*next).max(sent_up_to + 1);
                    if sent_up_to < lock(&self.log).last_index() {
                        Replication::More
                    } else {
                        Replication::UpToDate
                    }
                } else {
                    let current = st.next_index.get(peer).copied().unwrap_or(1);
                    let hint = match response.conflict_index {
                        0 => current.saturating_sub(1),
                        conflict => conflict,
                    };
                    st.next_index
                        .insert(peer.to_string(), hint.min(current.saturating_sub(1)).max(1));
                    Replication::More
                }
            }
        };

        if response.success && !matches!(outcome, Replication::Idle) {
            self.advance_commit();
            self.apply_committed();
        }
        self.ack_signal.notify_waiters();
        outcome
    }

    /// Sends the whole state machine to `peer`, in parts, and moves its
    /// next index after the snapshot.
    async fn send_snapshot(&self, peer: &str) -> Replication {
        let Some(machine) = lock(&self.state_machine).clone() else {
            return Replication::Idle;
        };
        let term = lock(&self.state).term;
        let snapshot = match machine.snapshot() {
            Ok(snapshot) => snapshot,
            Err(e) => {
                tracing::error!("Cannot take a snapshot for {}: {}", peer, e);
                return Replication::Unreachable;
            }
        };
        let mut client = match raft_rpc_client::snapshot_client(peer) {
            Ok(client) => client,
            Err(e) => {
                tracing::error!("Invalid peer address {}: {}", peer, e);
                return Replication::Unreachable;
            }
        };
        tracing::info!(
            "{} sends {} a snapshot at entry {} ({} bytes)",
            self.node_id,
            peer,
            snapshot.index,
            snapshot.data.len()
        );
        let mut offset = 0;
        loop {
            let end = (offset + SNAPSHOT_CHUNK).min(snapshot.data.len());
            let chunk = SnapshotChunk {
                term,
                leader_id: self.node_id.clone(),
                last_index: snapshot.index,
                last_term: snapshot.term,
                offset: offset as u64,
                data: snapshot.data[offset..end].to_vec(),
                done: end == snapshot.data.len(),
            };
            let response = match raft_rpc_client::install_snapshot(&mut client, &chunk).await {
                Ok(response) => response,
                Err(e) => {
                    tracing::warn!("Snapshot to {} failed: {}", peer, e);
                    return Replication::Unreachable;
                }
            };
            let mut st = lock(&self.state);
            if response.term > st.term {
                Self::become_follower(&mut st, response.term, None);
                st.last_contact = Instant::now();
                if let Err(e) = self.persist_state(&st) {
                    tracing::error!("Cannot persist raft state: {}", e);
                }
                return Replication::Idle;
            }
            if st.role != RaftRole::Leader || st.term != term || !response.success {
                return Replication::Idle;
            }
            if chunk.done {
                st.last_ack.insert(peer.to_string(), Instant::now());
                let matched = st.match_index.entry(peer.to_string()).or_insert(0);
                *matched = (*matched).max(snapshot.index);
                st.next_index.insert(peer.to_string(), snapshot.index + 1);
                return Replication::More;
            }
            drop(st);
            offset = end;
        }
    }

    /// Receives one part of a snapshot from the leader, and installs the
    /// snapshot with its last part.
    pub fn handle_install_snapshot(&self, chunk: SnapshotChunk) -> (u64, bool) {
        let _serial = lock(&self.apply_lock);
        let mut st = lock(&self.state);
        if chunk.term < st.term || self.is_halted() {
            return (st.term, false);
        }
        if (chunk.term > st.term || st.role != RaftRole::Follower)
            && Self::become_follower(&mut st, chunk.term, None)
            && let Err(e) = self.persist_state(&st)
        {
            tracing::error!("Cannot persist raft state: {}", e);
            return (st.term, false);
        }
        st.leader_id = Some(chunk.leader_id.clone());
        st.last_contact = Instant::now();

        let mut incoming = lock(&self.incoming);
        if chunk.offset == 0 {
            *incoming = Some(Incoming {
                index: chunk.last_index,
                term: chunk.last_term,
                data: Vec::new(),
            });
        }
        let Some(receiving) = incoming.as_mut() else {
            return (st.term, false);
        };
        if receiving.index != chunk.last_index
            || receiving.term != chunk.last_term
            || receiving.data.len() as u64 != chunk.offset
        {
            *incoming = None;
            return (st.term, false);
        }
        receiving.data.extend_from_slice(&chunk.data);
        if !chunk.done {
            return (st.term, true);
        }
        let Some(received) = incoming.take() else {
            return (st.term, false);
        };
        drop(incoming);
        if received.index <= st.last_applied {
            return (st.term, true);
        }
        let Some(machine) = lock(&self.state_machine).clone() else {
            return (st.term, false);
        };
        let snapshot = Snapshot {
            index: received.index,
            term: received.term,
            data: received.data,
        };
        if let Err(e) = machine.install(&snapshot) {
            tracing::error!(
                "Cannot install the snapshot at entry {}: {}",
                snapshot.index,
                e
            );
            return (st.term, false);
        }
        // The log keeps the entries after the snapshot if it holds the
        // snapshot's last entry; otherwise they may conflict, and go.
        let mut log = lock(&self.log);
        let kept = if log.term(snapshot.index) == Some(snapshot.term) {
            log.slice(snapshot.index + 1, log.last_index(), usize::MAX)
        } else {
            Vec::new()
        };
        let result = match lock(&self.storage).as_mut() {
            Some(storage) => storage.compact(snapshot.index, snapshot.term, &kept),
            None => Ok(()),
        };
        if let Err(e) = result {
            self.halt_async(format!(
                "cannot rewrite the Raft log after a snapshot: {}",
                e
            ));
            return (st.term, false);
        }
        if kept.is_empty() {
            log.reset(snapshot.index, snapshot.term);
        } else {
            log.compact(snapshot.index, snapshot.term);
        }
        st.commit_index = st.commit_index.max(snapshot.index);
        st.last_applied = snapshot.index;
        self.applied.send_replace(snapshot.index);
        tracing::info!(
            "{} installed a snapshot at entry {} from {}",
            self.node_id,
            snapshot.index,
            chunk.leader_id
        );
        (st.term, true)
    }

    async fn peer_loop(self: Arc<Self>, peer: String) {
        let mut client = match raft_rpc_client::lazy_client(&peer) {
            Ok(client) => client,
            Err(e) => {
                tracing::error!("Invalid peer address {}: {}", peer, e);
                return;
            }
        };
        loop {
            if self.is_halted() {
                return;
            }
            let notified = self.replicate_signal.notified();
            if let Replication::More = self.replicate_to(&peer, &mut client).await {
                continue;
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep(self.heartbeat) => {}
            }
        }
    }

    async fn election_loop(self: Arc<Self>) {
        if self.get_peers().is_empty() {
            self.run_election().await;
        }
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if self.is_halted() {
                return;
            }
            let peers = self.get_peers();
            let start_election = {
                let mut st = lock(&self.state);
                if st.role == RaftRole::Leader {
                    let window = Duration::from_millis(self.election_ms * 2);
                    let reachable = 1 + peers
                        .iter()
                        .filter(|p| {
                            st.last_ack
                                .get(*p)
                                .map(|at| at.elapsed() < window)
                                .unwrap_or(false)
                        })
                        .count();
                    if reachable < majority(peers.len() + 1) {
                        tracing::warn!(
                            "{} lost contact with the majority, stepping down",
                            self.node_id
                        );
                        let term = st.term;
                        Self::become_follower(&mut st, term, None);
                        st.last_contact = Instant::now();
                    }
                    false
                } else {
                    st.last_contact.elapsed() >= st.election_timeout
                }
            };
            if start_election {
                self.run_election().await;
            }
        }
    }
}

pub fn start_raft_tasks(node: Arc<RaftNode>) -> tokio::task::JoinHandle<()> {
    for peer in node.get_peers() {
        tokio::spawn(node.clone().peer_loop(peer));
    }
    tokio::spawn(node.election_loop())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state machine that records the data of the entries it applies.
    #[derive(Default)]
    struct Recorder {
        data: Mutex<Vec<Vec<u8>>>,
        applied: Mutex<(u64, u64)>,
        refuse: Option<Vec<u8>>,
    }

    impl Recorder {
        fn data(&self) -> Vec<Vec<u8>> {
            lock(&self.data).clone()
        }
    }

    impl StateMachine for Recorder {
        fn apply(&self, index: u64, term: u64, data: &[u8]) -> Result<()> {
            if self.refuse.as_deref() == Some(data) {
                return Err(crate::Error::Internal("cannot apply".to_string()));
            }
            if !data.is_empty() {
                lock(&self.data).push(data.to_vec());
            }
            *lock(&self.applied) = (index, term);
            Ok(())
        }

        fn applied(&self) -> Result<(u64, u64)> {
            Ok(*lock(&self.applied))
        }

        fn sync(&self) -> Result<()> {
            Ok(())
        }

        fn snapshot(&self) -> Result<Snapshot> {
            let (index, term) = *lock(&self.applied);
            let data = postcard::to_stdvec(&*lock(&self.data))
                .map_err(|e| crate::Error::Internal(e.to_string()))?;
            Ok(Snapshot { index, term, data })
        }

        fn install(&self, snapshot: &Snapshot) -> Result<()> {
            *lock(&self.data) = postcard::from_bytes(&snapshot.data)
                .map_err(|e| crate::Error::Internal(e.to_string()))?;
            *lock(&self.applied) = (snapshot.index, snapshot.term);
            Ok(())
        }
    }

    fn with_recorder(node: &RaftNode) -> Arc<Recorder> {
        let recorder = Arc::new(Recorder::default());
        node.set_state_machine(recorder.clone()).unwrap();
        recorder
    }

    fn log_data(node: &RaftNode) -> Vec<Vec<u8>> {
        lock(&node.log)
            .entries()
            .iter()
            .map(|e| e.data.clone())
            .collect()
    }

    fn entry(term: u64, index: u64, data: &[u8]) -> LogEntry {
        LogEntry {
            term,
            index,
            data: data.to_vec(),
        }
    }

    fn append(term: u64, prev: (u64, u64), entries: Vec<LogEntry>, commit: u64) -> AppendRequest {
        AppendRequest {
            term,
            leader_id: "leader".to_string(),
            prev_log_index: prev.0,
            prev_log_term: prev.1,
            entries,
            leader_commit: commit,
        }
    }

    #[test]
    fn vote_requires_an_up_to_date_log() {
        let node = RaftNode::new("n1".to_string());
        node.handle_append_entries(append(2, (0, 0), vec![entry(2, 1, b"x")], 0));
        let stale = node.handle_request_vote(VoteRequest {
            term: 3,
            candidate_id: "n2".to_string(),
            last_log_index: 5,
            last_log_term: 1,
        });
        assert!(!stale.vote_granted);
        assert_eq!(stale.term, 3);
        let fresh = node.handle_request_vote(VoteRequest {
            term: 3,
            candidate_id: "n3".to_string(),
            last_log_index: 1,
            last_log_term: 2,
        });
        assert!(fresh.vote_granted);
        let second = node.handle_request_vote(VoteRequest {
            term: 3,
            candidate_id: "n2".to_string(),
            last_log_index: 9,
            last_log_term: 3,
        });
        assert!(!second.vote_granted);
    }

    #[test]
    fn append_rejects_stale_terms_and_gaps() {
        let node = RaftNode::new("n1".to_string());
        node.step_down(5, None);
        let stale = node.handle_append_entries(append(4, (0, 0), vec![], 0));
        assert!(!stale.success);
        assert_eq!(stale.term, 5);
        let gap = node.handle_append_entries(append(5, (3, 5), vec![], 0));
        assert!(!gap.success);
        assert_eq!(gap.conflict_index, 1);
    }

    #[test]
    fn conflicting_entries_are_replaced_and_applied_once() {
        let node = RaftNode::new("n1".to_string());
        let recorder = with_recorder(&node);

        node.handle_append_entries(append(
            1,
            (0, 0),
            vec![entry(1, 1, b"a"), entry(1, 2, b"b"), entry(1, 3, b"c")],
            1,
        ));
        let mismatch = node.handle_append_entries(append(2, (3, 2), vec![], 1));
        assert!(!mismatch.success);
        assert_eq!(mismatch.conflict_index, 1);

        let ok = node.handle_append_entries(append(
            2,
            (1, 1),
            vec![entry(2, 2, b"B"), entry(2, 3, b"C")],
            3,
        ));
        assert!(ok.success);
        assert_eq!(
            log_data(&node),
            vec![b"a".to_vec(), b"B".to_vec(), b"C".to_vec()]
        );
        assert_eq!(node.commit_index(), 3);
        assert_eq!(
            recorder.data(),
            vec![b"a".to_vec(), b"B".to_vec(), b"C".to_vec()]
        );

        node.handle_append_entries(append(2, (3, 2), vec![], 3));
        assert_eq!(recorder.data().len(), 3);
    }

    #[tokio::test]
    async fn single_node_commits_on_its_own() {
        let node = Arc::new(RaftNode::new("solo".to_string()));
        let recorder = with_recorder(&node);
        node.run_election().await;
        assert!(node.is_leader());
        assert_eq!(node.get_term(), 1);
        let index = node.propose(b"put k".to_vec()).await.unwrap();
        assert_eq!(index, 2);
        assert_eq!(node.commit_index(), 2);
        assert_eq!(recorder.data(), vec![b"put k".to_vec()]);
    }

    #[tokio::test]
    async fn leader_reads_wait_for_committed_writes() {
        let node = Arc::new(RaftNode::new("solo".to_string()));
        assert!(node.read_index().await.is_err());
        node.run_election().await;
        let index = node.propose(b"x".to_vec()).await.unwrap();
        assert!(node.read_index().await.unwrap() >= index);
        node.read_barrier().await.unwrap();
        assert!(node.last_applied() >= index);
    }

    #[tokio::test]
    async fn followers_cannot_propose() {
        let node = RaftNode::new("n1".to_string());
        node.step_down(1, Some("n2".to_string()));
        match node.propose(b"x".to_vec()).await {
            Err(crate::Error::NotLeader(leader)) => assert_eq!(leader, "n2"),
            other => panic!("unexpected result: {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn an_entry_that_cannot_be_applied_stops_the_node() {
        let node = Arc::new(RaftNode::new("n1".to_string()));
        node.set_state_machine(Arc::new(Recorder {
            refuse: Some(b"bad".to_vec()),
            ..Recorder::default()
        }))
        .unwrap();
        node.become_leader();
        node.propose(b"good".to_vec()).await.unwrap();
        assert!(node.propose(b"bad".to_vec()).await.is_err());
        assert!(node.halted().await.contains("cannot apply Raft entry 2"));
        assert!(!node.is_leader());
        assert_eq!(node.last_applied(), 1);
        assert!(node.propose(b"good".to_vec()).await.is_err());
        let vote = node.handle_request_vote(VoteRequest {
            term: 9,
            candidate_id: "n2".to_string(),
            last_log_index: 10,
            last_log_term: 9,
        });
        assert!(!vote.vote_granted);
    }

    #[tokio::test]
    async fn the_log_is_compacted_once_enough_entries_are_applied() {
        let node = Arc::new(RaftNode::new("solo".to_string()));
        let recorder = with_recorder(&node);
        node.set_snapshot_every(20);
        node.run_election().await;
        for i in 0..50u32 {
            node.propose(i.to_le_bytes().to_vec()).await.unwrap();
        }
        assert_eq!(recorder.data().len(), 50);
        assert_eq!(node.last_applied(), 51);
        assert!(node.snapshot_index() >= 20, "{}", node.snapshot_index());
        assert!(lock(&node.log).entries().len() < 50);
        assert_eq!(node.last_log_index(), 51);
    }

    #[test]
    fn a_follower_installs_a_snapshot_and_takes_entries_after_it() {
        let leader = RaftNode::new("leader".to_string());
        let source = with_recorder(&leader);
        source.apply(1, 1, b"a").unwrap();
        source.apply(2, 1, b"b").unwrap();
        let snapshot = source.snapshot().unwrap();

        let node = RaftNode::new("n1".to_string());
        let recorder = with_recorder(&node);
        node.handle_append_entries(append(1, (0, 0), vec![entry(1, 1, b"stale")], 0));
        let half = snapshot.data.len() / 2;
        let chunk = |offset: usize, end: usize, done: bool| SnapshotChunk {
            term: 2,
            leader_id: "leader".to_string(),
            last_index: snapshot.index,
            last_term: snapshot.term,
            offset: offset as u64,
            data: snapshot.data[offset..end].to_vec(),
            done,
        };
        assert_eq!(
            node.handle_install_snapshot(chunk(0, half, false)),
            (2, true)
        );
        assert_eq!(
            node.handle_install_snapshot(chunk(half + 1, snapshot.data.len(), true)),
            (2, false)
        );
        assert_eq!(
            node.handle_install_snapshot(chunk(0, half, false)),
            (2, true)
        );
        assert_eq!(
            node.handle_install_snapshot(chunk(half, snapshot.data.len(), true)),
            (2, true)
        );
        assert_eq!(recorder.data(), vec![b"a".to_vec(), b"b".to_vec()]);
        assert_eq!((node.snapshot_index(), node.last_applied()), (2, 2));
        assert!(log_data(&node).is_empty());

        let next = node.handle_append_entries(append(2, (2, 1), vec![entry(2, 3, b"c")], 3));
        assert!(next.success);
        assert_eq!(recorder.data().len(), 3);
    }
}
