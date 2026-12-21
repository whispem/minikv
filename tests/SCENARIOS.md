# Test Scenarios - minikv v3.0.0

This document defines manual validation scenarios for minikv v3.0.0. Each scenario gives its context, its steps, its success criteria, and the automated test that covers it when there is one.

Unless a scenario says otherwise, start a local cluster with:

```bash
make serve
export MINIKV_TLS_CA=./data/certs/ca.pem MINIKV_TOKEN=$(cat ./data/token)
```

Every request below goes over HTTPS with `--cacert "$MINIKV_TLS_CA"` and, apart from the health checks, `-H "Authorization: Bearer $MINIKV_TOKEN"`. `make serve` runs 3 coordinators (HTTP on 8000, 8002, 8004) and 3 volumes (HTTP on 6000, 6002, 6004). On a coordinator, `GET /admin/status` reports its role, term, leader, commit index, applied index, last log index, snapshot index, and the volumes it considers live.

The whole distributed path replays in one command:

```bash
cargo test --release --test distributed_cluster -- --nocapture
```

## 1. Distributed Write Path

Automated: `tests/distributed_cluster.rs`, with real processes.

Context: a write goes through the leader, reaches every replica, and becomes visible on every coordinator.

Steps:
1. Read `GET /admin/status` on 8000, 8002 and 8004 to find the leader.
2. `PUT /s3/demo/hello.txt` on the leader.
3. Read `GET /health` on the three volumes and compare `total_keys`.
4. `GET /s3/demo/hello.txt` on each coordinator.

Success criteria:
- The write answers `200` on the leader.
- The object lands on 3 volumes.
- Every coordinator returns the value right after the write, with no retry.

## 2. Leader Redirect

Automated: `tests/distributed_cluster.rs`.

Context: a follower refuses writes and names the leader.

Steps:
1. Send `PUT /s3/demo/hello.txt` to a coordinator that is not the leader.
2. Read the status code and the `x-minikv-leader` header.
3. Check the volumes' `total_keys`.

Success criteria:
- The follower answers `503`.
- The header carries the leader's address.
- Nothing was written on the volumes.

## 3. Leader Failover

Automated: `tests/distributed_cluster.rs`.

Context: the cluster elects a new leader when the current one disappears.

Steps:
1. Note the current term with `GET /admin/status`.
2. Kill the leader: `lsof -ti tcp:<leader port> -sTCP:LISTEN | xargs kill`.
3. Poll `GET /admin/status` on the two remaining coordinators.
4. Write a new object on the new leader, then read it back.

Success criteria:
- A new leader appears in about a second, with a higher term.
- Writes work again on the new leader.
- Objects written before the failure are still readable.

## 4. Coordinator Restart and Catch-Up

Automated: `tests/distributed_cluster.rs`.

Context: a coordinator that was down rejoins and replays what it missed.

Steps:
1. Stop one coordinator, then write two or three objects through the leader.
2. Restart the stopped coordinator with the same `--db` directory.
3. Poll its `GET /admin/status` until `last_applied` matches the leader's `commit_index`.
4. Read the objects written during the outage from that coordinator.

Success criteria:
- The restarted node recovers its term and its log from disk.
- It catches up without a manual step.
- Its reads return the same values as the leader's.

## 5. Overwrite and Blob Cleanup

Automated: `tests/distributed_cluster.rs`.

Context: each version of an object gets its own blob, and the old one is removed.

Steps:
1. `PUT` an object, then read `total_keys` on each volume.
2. `PUT` the same key with a different body.
3. Read the object from every coordinator.
4. Read `total_keys` again on each volume.

Success criteria:
- Every coordinator returns the new value.
- The key count comes back to its previous level once the old blob is deleted.

## 6. Delete Propagation

Automated: `tests/distributed_cluster.rs`.

Context: a delete is replicated and the blobs are removed.

Steps:
1. `DELETE /s3/demo/hello.txt` on the leader.
2. `GET` the same key on all three coordinators.
3. Check `total_keys` on the volumes.

Success criteria:
- The delete answers `204`.
- Every coordinator answers `404`.
- The blobs are gone from the volumes.

## 7. Volume Loss and Degraded Reads

Automated: `tests/distributed_cluster.rs` (it kills 2 of the 3 volumes).

Context: reads survive as long as one replica holds the blob.

Steps:
1. Write an object with 3 replicas.
2. Stop one volume, then a second one.
3. Read the object from every coordinator.
4. Read `GET /admin/status`: the dead volumes leave the live list after 5 seconds without a heartbeat.
5. Restart the volumes.

Success criteria:
- Reads keep working on the surviving replica, with the BLAKE3 hash checked.
- The status endpoint reflects the live volumes.
- A restarted volume registers itself again through its heartbeat.

A lost copy comes back with `POST /admin/repair` (scenario 12).

## 8. Raft State Machine

Automated: unit tests in `src/coordinator/raft_node.rs`, `raft_log.rs` and `raft_storage.rs`, and `tests/split_brain.rs`. They run in a single process, without the network: they exercise the state machine, not a live cluster. A live cluster is `tests/distributed_cluster.rs`, `tests/snapshots.rs` and `tests/linearizability.rs`.

Context: votes, log conflicts, compaction and persistence behave as the Raft paper describes.

Steps:
1. `cargo test --lib coordinator::raft`
2. `cargo test --test split_brain --test snapshots`

Success criteria:
- A vote is refused to a candidate whose log is behind.
- A conflicting entry is replaced and applied once.
- A follower refuses stale terms and gaps, and installs a snapshot sent in parts.
- A reopened log recovers its term and its snapshot index, and drops a torn tail.

## 9. Durability After a Crash

Automated: `tests/crash.rs` with real processes killed with SIGKILL; the unit tests of `src/volume/blob.rs` and `src/coordinator/raft_storage.rs` cut the files at every byte.

Context: a node recovers every write it acknowledged after an abrupt stop.

Steps:
1. Write keys through the cluster.
2. Kill a coordinator or a volume with `kill -9`.
3. Restart it and read the keys back.

Success criteria:
- Every acknowledged write reads back with its value.
- A record cut short at the end of a file is dropped rather than read.
- A key deleted before the restart stays deleted.

## 10. S3-Compatible API

Automated: `tests/s3_api.rs`, with real processes.

Context: the S3 routes behave like the plain key routes.

Steps:
1. `PUT /s3/<bucket>/<key>` with a binary body.
2. `GET` it back and compare the bytes.
3. `GET` a key that does not exist.
4. Overwrite a key, then write several objects in the same bucket.

Success criteria:
- The bytes come back unchanged.
- A missing key answers `404`.
- Overwrites and multiple objects behave as expected.

## 11. Load

Automated: none in the CI. `make bench` measures a cluster started with `make serve`; `docs/benchmarks.md` gives the method and the figures measured for 3.0.0.

Steps:
1. `make serve`, then `make bench` in another terminal.
2. Watch `GET /metrics` and the logs in `./data` meanwhile.

Success criteria:
- No crash, no unbounded memory growth.
- The figures and the machine are recorded with the method of `docs/benchmarks.md`.

## 12. Verify, Repair and Compact

Automated: `tests/maintenance.rs`, with real processes.

Steps:
1. Write keys, then stop one volume.
2. `POST /admin/verify` on the leader, then `POST /admin/repair`, then `POST /admin/verify` again.
3. Delete keys, then `POST /admin/compact`.

Success criteria:
- Verify counts the copies on the stopped volume and the under-replicated keys.
- After the repair, every key has `--replicas` healthy copies on live volumes.
- Compaction reports fewer bytes after than before, and every remaining key reads back.

## 13. Linearizability Under Faults

Automated: `tests/linearizability.rs` (40 seconds).

Context: clients put, get and delete keys while the leader is killed or frozen with SIGSTOP, a follower is killed and a volume is killed.

Success criteria:
- The checker finds, for every key, an order of the operations that a single copy of the key would give and that respects their real-time order.

## 14. Backup and Restore

Automated: `tests/backup.rs`.

Steps:
1. `minikv backup --out ./minikv.backup`
2. On another cluster: `minikv restore ./minikv.backup`

Success criteria:
- Every key reads back with its value on the other cluster.
- A file with one byte changed is refused before any key is written.

## 15. TLS and Token

Automated: `tests/security.rs`.

Success criteria:
- A request without the token answers `401`; plain HTTP gets no answer.
- A body over `--max-value-bytes` answers `413`, a key over 1024 bytes `400`.

## Not Implemented

Nothing to validate yet:

- Writes with `X-Minikv-TTL`: they answer `501`

## Execution Notes

- Record the commands, the timestamps and the environment.
- Capture logs (`./data/*.log` when the cluster comes from `make serve`) and `/metrics` output for any failure.
- Store outcomes in `tests/RESULT_TEMPLATE.md`.
