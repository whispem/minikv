# minikv

Distributed key-value and object store in Rust, with Raft-replicated metadata, two-phase commit to the volume servers, TLS and a token on every request.

[![Repo](https://img.shields.io/badge/github-whispem%2Fminikv-blue)](https://github.com/whispem/minikv)
[![Rust](https://img.shields.io/badge/rust-1.100+-orange.svg)](https://rustup.rs/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![CI](https://github.com/whispem/minikv/actions/workflows/ci.yml/badge.svg)](https://github.com/whispem/minikv/actions/workflows/ci.yml)

## v3.0.0

v3.0.0 does less than 2.0, and tests what it does.

It keeps the distributed store: Raft for the metadata, two-phase commit to the volumes, KV and S3-compatible routes. It removes what did not work as described:

- the vector, time-series and watch APIs, `/batch`, `/range`, `/search`, `/transaction`, import and export, the admin dashboard: none was replicated, atomic or safe for binary values;
- API keys, JWT, RBAC, quotas, encryption and the audit log, which the HTTP API never applied;
- the Python SDK, the Helm chart, the Kubernetes manifests and the OpenTelemetry stack;
- the `minikv-coord` and `minikv-volume` binaries, the configuration files and the volume WAL.

Each removal, with its reason, is in the [CHANGELOG](CHANGELOG.md), marked **BREAKING**.

What 3.0.0 adds:

- TLS and a token on every request (`minikv certs` creates the certificates), size limits and time limits;
- one binary, `minikv`, configured with options and `MINIKV_*` variables;
- Raft snapshots, `minikv backup` and `minikv restore`, and `POST /admin/verify`, `/admin/repair` and `/admin/compact`;
- tests under faults: linearizability with nodes killed and frozen, durability under SIGKILL, fuzzing of every file format ([How correctness is verified](#how-correctness-is-verified));
- benchmarks with their method and machine ([docs/benchmarks.md](docs/benchmarks.md)).

3.0.0 does not read the data of 2.x: coordinators and volumes refuse a 2.x directory at startup. To keep using 2.x, or what 3.0.0 removes, install the last 2.x release, whose code is at the tag [`v2.0.2`](https://github.com/whispem/minikv/tree/v2.0.2):

```bash
cargo install minikv --version 2.0.2
```

The roadmap published with 2.0.1 is replaced: see [Roadmap](#roadmap).

## v2.0.2

v2.0.2 is a maintenance release:

- minikv builds with GCC 15, the compiler of Ubuntu 26.04 and other recent distributions (RocksDB 0.25), uses the Rust 2024 edition, and requires Rust 1.88 or newer.
- The coordinators listen on port 8000 (HTTP) and 8001 (gRPC) by default, and the CLI, the scripts, Docker and docker-compose use the same ports.
- `minikv-coord` gives priority to its flags, then to the `MINIKV_COORDINATOR__*` variables, then to its configuration files, and stops on an invalid value.
- A time series holds one point per timestamp: writing the same points again no longer doubles them.

Some of these changes break existing setups: see the [CHANGELOG](CHANGELOG.md).

## v2.0.1

v2.0.1 is a correction release. Where 2.0.0 reported work that it did not do, minikv now fails explicitly:

- The cluster operations (verify, repair, compact, scale), backups, restores and TTLs answer `501 Not Implemented`, and the matching CLI commands exit with status 1. See [Operations](#operations).
- `/metrics` follows the Prometheus text format and only exports what minikv measures.
- A volume server that restarts rebuilds its index from its segments and its WAL: deleted blobs no longer come back.
- Two time-series writes in the same hour are both kept.

See the [CHANGELOG](CHANGELOG.md), and its correction note on earlier entries.

## v2.0.0

v2.0.0 reworks the distributed layer.

- Coordinators replicate metadata through a persistent Raft log: elections with log up-to-date checks, majority commit, automatic failover.
- Writes use two-phase commit between the leader and the volume servers, with one blob per object version.
- Reads are linearizable on every coordinator (ReadIndex).
- Volume servers run a gRPC storage service and send heartbeats to every coordinator.
- A new end-to-end test runs 3 coordinators and 3 volumes, and kills the leader along the way.

The v1.0.0 time-series API, vector search and Python SDK are unchanged. The Helm chart does not start a working cluster (see [Operations and Release Engineering](#operations-and-release-engineering)).

## Table of Contents

- [What is minikv](#what-is-minikv)
- [How it works](#how-it-works)
- [How correctness is verified](#how-correctness-is-verified)
- [Quick Start](#quick-start)
- [Core Features](#core-features)
- [Operations](#operations)
- [Operations and Release Engineering](#operations-and-release-engineering)
- [Benchmarks](#benchmarks)
- [Roadmap](#roadmap)
- [Development](#development)
- [Contributing](#contributing)

## What is minikv

minikv is a distributed key-value and object store, small enough to be read whole.

- Consistency: Raft-replicated metadata, two-phase commit to the volume servers, linearizable reads and writes.
- Durability: every acknowledged write is fsynced on a majority of coordinators and on its volumes; every record on disk carries a checksum.
- Security: TLS between every node and client, mutual TLS between nodes, a token on every request.

## How it works

A cluster has two kinds of nodes: coordinators, which form a Raft group and hold the metadata, and volume servers, which hold the bytes. Each volume server sends a heartbeat to every coordinator listed in `--coordinators`.

```mermaid
flowchart LR
  client[Client: HTTPS and token]:::ref
  leader[Leader coordinator]:::step
  followers[Follower coordinators]:::step
  raft[(Raft log, fsynced on a majority)]:::data
  meta[(RocksDB metadata)]:::data
  volumes[Volume servers: prepare, then commit]:::step
  segments[(Segments, fsynced, CRC32)]:::data
  client -- PUT --> leader
  leader -- bytes and BLAKE3 --> volumes
  volumes --> segments
  leader -- metadata entry --> raft
  raft --> followers
  raft --> meta
  client -- GET on any coordinator --> followers
  followers -- ReadIndex --> leader
  followers -- pull, check BLAKE3 --> volumes
  classDef ref fill:#0E5E6F,stroke:#0A4A57,color:#FFFFFF
  classDef step fill:#13959B,stroke:#0A4A57,color:#FFFFFF
  classDef data fill:#D3EEEE,stroke:#0A4A57,color:#0A4A57
  classDef check fill:#FFFFFF,stroke:#0A4A57,stroke-dasharray:5 5,color:#0A4A57
  linkStyle default stroke:#13959B
```

A write (`PUT`) goes through the leader:

1. The leader picks the target volumes with rendezvous hashing (HRW).
2. Prepare: each target volume receives the bytes and checks their size and BLAKE3 hash, without making them visible.
3. Commit: each volume persists the blob. If one of them fails, the write is rolled back everywhere.
4. The leader appends the new metadata to its Raft log and answers once a majority of coordinators has stored it.
5. The blob of the previous version is deleted in the background.

A read (`GET`) works on any coordinator:

1. The coordinator asks the leader for its commit index (ReadIndex) and waits until it has applied it.
2. It reads the metadata locally, fetches the blob from a live replica and checks its BLAKE3 hash.

If the leader goes down, the remaining coordinators elect a new one within about a second. A follower answers writes with `503` and an `x-minikv-leader` header that names the leader.

### Placement

Each key is stored on the `replicas` live volumes that rank highest for it. The weight of a volume is the first 8 bytes of BLAKE3(key followed by the volume id), read as a little-endian integer; on a tie, the smaller volume id wins. The choice depends only on the key and on the set of live volumes, not on their order. When fewer volumes are live than `replicas`, the write goes to all of them, and the leader logs a warning. Reads do not recompute the placement: they use the replicas recorded in the key's metadata.

There are no shards: the `num_shards` setting is ignored.

## How correctness is verified

Every check below runs in the CI, on every push.

```mermaid
flowchart TB
  code[minikv 3.0.0]:::ref
  unit[Unit tests: Raft log and node, Raft files cut at every byte, metadata, segments cut at every byte, backup files]:::step
  fuzz[Fuzzing, 60 s per target: Raft log and state, Raft commands, volume segments, backup files, client keys and tokens]:::step
  crash[tests/crash.rs: a coordinator, then a volume, killed with SIGKILL during writes]:::step
  lin[tests/linearizability.rs: leader killed and frozen, follower and volume killed, history checked key by key]:::step
  cluster[Cluster tests: failover, snapshots, verify, repair, compact, backup and restore, TLS and token]:::step
  r1[No panic on damaged input; data read back is data written]:::check
  r2[Every acknowledged write reads back]:::check
  r3[Every history is linearizable]:::check
  r4[Each operation does what its test describes]:::check
  code --> unit
  code --> fuzz
  code --> crash
  code --> lin
  code --> cluster
  unit --> r1
  fuzz --> r1
  crash --> r2
  lin --> r3
  cluster --> r4
  classDef ref fill:#0E5E6F,stroke:#0A4A57,color:#FFFFFF
  classDef step fill:#13959B,stroke:#0A4A57,color:#FFFFFF
  classDef data fill:#D3EEEE,stroke:#0A4A57,color:#0A4A57
  classDef check fill:#FFFFFF,stroke:#0A4A57,stroke-dasharray:5 5,color:#0A4A57
  linkStyle default stroke:#13959B
```

- Unit tests: `cargo test --lib`. The Raft log and state (`raft_storage`), the volume segments (`volume::blob`) and the backup files (`backup`) are cut at every byte and have bytes changed; the Raft node is tested on conflicts, halts, compaction and snapshots.
- Fuzzing: `make fuzz`, with cargo-fuzz and nightly Rust; 5 targets in `fuzz/`.
- `tests/crash.rs`: 4 clients write while a coordinator, then a volume, is killed with SIGKILL 3 times; every acknowledged write must read back with its value.
- `tests/linearizability.rs`: see [Consistency](#consistency). The faults are process faults only: the network between the nodes is never cut.
- Cluster tests with real processes: `distributed_cluster`, `snapshots`, `maintenance`, `backup`, `security`, `s3_api`, `cli`, `volume_restart`, `placement`, `metrics_format`, `admin_status`, `not_implemented`.

## Quick Start

Build and run a local cluster of 3 coordinators and 3 volumes:

```bash
git clone https://github.com/whispem/minikv.git
cd minikv
make serve
```

`make serve` writes the certificates to `./data/certs` and a random token to `./data/token`. Every node serves HTTPS only, and every request but the health checks carries the token:

```bash
export MINIKV_TLS_CA=./data/certs/ca.pem MINIKV_TOKEN=$(cat ./data/token)
curl --cacert "$MINIKV_TLS_CA" https://127.0.0.1:8000/health/ready
curl --cacert "$MINIKV_TLS_CA" -H "Authorization: Bearer $MINIKV_TOKEN" https://127.0.0.1:8000/admin/status
```

Store an object, then read it from the other coordinators. The coordinators listen on ports 8000, 8002 and 8004. Writes go to the leader: if coordinator 1 is not the leader, the `PUT` answers `503` and the `x-minikv-leader` header tells you which one is.

```bash
auth="Authorization: Bearer $MINIKV_TOKEN"
curl --cacert "$MINIKV_TLS_CA" -H "$auth" -X PUT --data-binary "hello" https://127.0.0.1:8000/s3/demo/hello.txt
curl --cacert "$MINIKV_TLS_CA" -H "$auth" https://127.0.0.1:8002/s3/demo/hello.txt
curl --cacert "$MINIKV_TLS_CA" -H "$auth" https://127.0.0.1:8004/s3/demo/hello.txt
```

### One binary

`minikv` runs every node and the client:

```bash
minikv certs --out ./certs coord-1 coord-2 coord-3 vol-1
export MINIKV_TOKEN=...      # at least 16 characters, the same on every node and client
export MINIKV_TLS_CA=./certs/ca.pem

MINIKV_TLS_CERT=./certs/coord-1.pem MINIKV_TLS_KEY=./certs/coord-1-key.pem \
  minikv coordinator --id coord-1 --peers coord-2:8001,coord-3:8001
MINIKV_TLS_CERT=./certs/vol-1.pem MINIKV_TLS_KEY=./certs/vol-1-key.pem \
  minikv volume --id vol-1 --coordinators coord-1:8000,coord-2:8000,coord-3:8000
minikv put my-key --file ./data.bin --coordinator coord-1:8000
minikv get my-key --output ./out.bin --coordinator coord-1:8000
minikv backup --out ./minikv.backup --coordinator coord-1:8000
minikv restore ./minikv.backup --coordinator coord-1:8000
```

minikv reads no configuration file. Every option can also come from the `MINIKV_*` variable named after it: `--peers` from `MINIKV_PEERS`, `--coordinator` from `MINIKV_COORDINATOR`. An option given on the command line wins. `minikv coordinator --help` and `minikv volume --help` list the options and their defaults. `docker-compose.yml` starts a cluster of 3 coordinators and 3 volumes from one image; its first lines say how to create the certificates and the token.

### Security

- Between the nodes, gRPC uses mutual TLS: each node presents a certificate signed by the cluster CA and checks the certificate of the other. A node without one is refused.
- The HTTP API is served over TLS only. Every request but `/health/live` and `/health/ready` carries the token, `Authorization: Bearer <token>`; without it, the answer is `401`. The volumes send it with their heartbeats.
- A node does not start without its certificate, key, CA and a token of at least 16 characters.
- A key must be 1 to 1024 bytes long, without control characters; any other gets `400`. A body over `--max-value-bytes` (64 MiB by default, and at most) gets `413`. A request gets `503` after 30 seconds, or at once when the coordinator already serves 1024 requests; a write that times out may still be applied.
- `minikv certs` creates the CA and the node certificates (see `certs/README.md`). The certificates can also come from another CA, as long as each one names the host the other nodes use and allows both TLS server and client use.

### Durability

- A write is acknowledged after the Raft entry that records it is fsynced on a majority of coordinators, and the value is fsynced in a segment of each of its volumes.
- The Raft log, the Raft state and the volume segments carry a CRC32 on every record; the values carry a BLAKE3 hash, checked on every read.
- After a crash, a record cut short at the end of a file is dropped. Any other unreadable record stops the node at startup, with the file and the offset in the error, rather than dropping data that may have been acknowledged.
- A coordinator that cannot write its log or apply a committed entry stops, and restarts from what is on disk.
- `tests/crash.rs` kills a coordinator, then a volume, with SIGKILL while clients write, three times each, and checks that every acknowledged write reads back.
- minikv 3.0.0 does not read the Raft and metadata files of minikv 2.x, which used bincode: a 2.x coordinator directory is refused with an error that says so.

### Consistency

- Writes go through the leader and are acknowledged once committed by a majority. Reads on any coordinator wait until it has applied everything the leader had committed when the read arrived (ReadIndex).
- `DELETE` answers `204` whether or not the key existed: two deletes of the same key can run at once, and both succeed.
- `tests/linearizability.rs` runs 3 coordinators and 3 volumes for 40 seconds. Six clients put, get and delete four keys, while the test kills the leader with SIGKILL, freezes it with SIGSTOP and wakes it, kills a follower and kills a volume, in turn. A checker then searches, key by key, for an order of the operations that a single copy of the key would give and that respects their real-time order. A write without a clear answer may have taken effect or not. The faults are process faults only: the network between the nodes is never cut.

### Snapshots

- Each coordinator writes every change of the metadata together with the index of its Raft entry. Once 10,000 entries are applied after the last snapshot (`--snapshot-every`), it syncs the metadata store and drops them from its log, keeping the last 1,000. A restart resumes after the last entry applied, without replaying the log from the start.
- A follower that needs entries the leader has dropped receives the leader's metadata as a snapshot, in parts of 1 MiB, and installs it in one fsynced RocksDB batch: after a crash, it holds the old metadata or the new.
- A snapshot is held in memory while it is sent and installed.
- `tests/snapshots.rs` checks that a follower stopped for 150 writes catches up from a snapshot, and that a restarted coordinator keeps its snapshot. `tests/linearizability.rs` compacts every 200 entries, so that snapshots are taken and installed during its faults.

### Backup and restore

- `minikv backup --out FILE` lists the keys (`GET /admin/keys`), then reads each one and writes it to `FILE.tmp`, renamed to `FILE` once complete. The file ends with the number of keys and a BLAKE3 hash of its content.
- The backup is not taken at one instant: a key written during the backup is saved as it was when it was read, and a key deleted before it was read is left out.
- `minikv restore FILE` reads the whole file and checks its hash before writing any key, then writes each key with `PUT`. Keys already in the cluster and absent from the file stay.
- `tests/backup.rs` backs up KV and S3 keys, refuses a file with one byte changed, and restores the file on another cluster.

### Volumes, verify, repair and compact

- A volume appends each put and each delete to its last segment file, with a CRC32, and fsyncs it before it answers. The segments are its only log: at startup, it reads them in order. A record cut short at the end of the last segment comes from an interrupted write, never acknowledged, and is dropped. A record that cannot be read elsewhere ends the reading of its segment: the volume starts without the records after it and reports the damage to `verify`.
- `POST /admin/verify` reads every blob of every live volume and checks each copy that the metadata lists against its size and BLAKE3. It counts the keys with `--replicas` healthy copies, with fewer, without a healthy copy on a live volume (`unavailable`) or at all (`lost`), and the blobs that no key refers to (`orphans`). It lists the first 100 problems.
- `POST /admin/repair` writes a healthy copy where one is missing or corrupted. A key with fewer than `--replicas` copies on live volumes gets copies on other live volumes, recorded through Raft only if the key still has the same blob; a volume that is not live leaves the list of the key when a copy replaces it. Orphans are reported, never removed: one may belong to a write in progress.
- `POST /admin/compact` rewrites the segments of every live volume, oldest first: the live records go to the last segment, which is fsynced before the old one is removed. A crash in between leaves both copies, and the later one wins.
- These three run on the leader, one at a time (`409` otherwise), without the 30 s limit of the other requests: they read every blob.
- `tests/maintenance.rs` stops a volume and flips a bit in another, then checks that verify finds both, that repair brings every key back to 2 healthy copies, and that compaction reclaims the space of deleted values.

## Core Features

Distribution and consistency:

- Raft consensus: leader election, persistent log replication, majority commit, log compaction and snapshots
- Two-phase commit between coordinators and volume servers, with replicated blobs checked by BLAKE3
- Linearizable reads on every coordinator (ReadIndex)
- Rendezvous hashing (HRW) placement across volume servers

Storage:

- Volume storage engine: append-only segments that are also its log, a CRC32 on every record, an index rebuilt from the segments at startup, and compaction
- RocksDB for coordinator metadata

APIs:

- HTTP REST and S3-compatible endpoints (PUT, GET, DELETE)
- gRPC internal communication (Raft between coordinators, 2PC with volumes)

## Operations

Writes, reads and deletes, the S3-compatible routes, leader failover, volume heartbeats, snapshots, `/health/live`, `/health/ready`, `/admin/status`, `/admin/keys`, `/admin/verify`, `/admin/repair`, `/admin/compact`, `minikv backup`, `minikv restore` and `/metrics` work.

A write with an `X-Minikv-TTL` header (`PUT /s3/:bucket/:key`, `PUT /:key`, `POST /:key`) answers `501 Not Implemented` with `{"error":"not implemented","feature":"ttl","roadmap":"3.1.0"}` and stores nothing.

`POST` and `PUT` on `/batch` and `/transaction`, removed in 3.0.0, answer `410 Gone` and store nothing.

The `minikv` CLI exits with:

- `0` on success;
- `1` when the coordinator answers an error to `get`, `put`, `delete`, `backup` or `restore`, or cannot be reached, or when a backup file is damaged. The message goes to standard error;
- `2` when the arguments are invalid.

## Operations and Release Engineering

Observability:

- Prometheus metrics at `/metrics` (text format 0.0.4): live volumes, keys and bytes per volume, Raft role, term and commit index, uptime

Runbooks:

- Release process, as run for v2.0.0: `docs/release-engineering-v2.0.0.md`

## Benchmarks

`make bench` measures a cluster started with `make serve`: writes and reads of 1 KiB and 1 MiB, 16 requests in flight, 20 seconds each. [docs/benchmarks.md](docs/benchmarks.md) gives the method, the machine (2 vCPU shared by the 6 nodes and the load generator) and the figures measured for 3.0.0.

## Roadmap

The roadmap published with 2.0.1 is replaced by this one.

3.1.0:

- TTL: an expiration time on a key. Until then, a write with `X-Minikv-TTL` answers `501`.

What became of the items of the 2.0.1 roadmap:

| Item of the 2.0.1 roadmap | In 3.0.0 |
|---|---|
| Read-only cluster verification (`verify`) | Done: `POST /admin/verify` |
| Re-replication of the replicas lost with a volume (`repair`) | Done: `POST /admin/repair` |
| Compaction of the volume segments (`compact`) | Done: `POST /admin/compact` |
| Raft log compaction and snapshots | Done |
| Authentication, RBAC, quotas and encryption enforced on the HTTP API | TLS and one token for the whole API; RBAC, quotas and encryption at rest are dropped |
| Point-in-time recovery (PITR) | Dropped; `minikv backup` and `minikv restore` save and write back every key |
| Write forwarding from followers to the leader | Not planned: a follower answers `503` and names the leader |
| Dynamic cluster membership (`scale`) | Not planned |
| Virtual shards, placement and rebalancing (`rebalance`) | Not planned |
| Kafka Connect sink/source templates for CDC | Dropped |
| Read replicas for analytical traffic | Dropped |
| Vector index acceleration (HNSW/PQ) | Dropped, with the vector API |
| Better analytics query ergonomics | Dropped |
| Distributed transactions scope expansion | Dropped, with `/transaction` |
| Multi-region active-passive with explicit failover | Dropped |
| Policy-driven data lifecycle automation | Dropped |
| Multi-region active-active | Dropped |
| WebAssembly UDF sandbox | Dropped |
| Global secondary indexes | Dropped |
| Expanded SQL layer | Dropped |

## Development

`make check` runs the checks of the CI: formatting, clippy, rustdoc and the tests, with `--locked`.

`make fuzz` runs each fuzz target of `fuzz/` for 60 seconds (`FUZZ_TIME=300 make fuzz` for longer). It needs nightly Rust and `cargo install cargo-fuzz`; the CI runs it on every push. The targets open Raft logs, Raft state files and volume segments damaged in arbitrary ways, compact volumes, apply arbitrary Raft entries, read arbitrary backup files, and check client keys and tokens. Nothing may panic, and data that reads back must be data that was written.

End-to-end cluster test (3 coordinators, 3 volumes, leader failover):

```bash
cargo test --release --test distributed_cluster -- --nocapture
```

Project layout:

```text
src/
  main.rs       # the minikv binary: coordinator, volume, put, get, delete, backup, restore, certs
  common/       # config, errors, hashing, metrics, Raft messages
  coordinator/  # Raft, metadata, placement, HTTP/gRPC APIs
  volume/       # volume node storage and APIs
examples/       # bench.rs, the load generator of make bench
fuzz/           # cargo-fuzz targets
docs/           # benchmarks, release engineering of v2.0.0
```

## Contributing

Bug reports and questions are welcome. Pull requests of code are not accepted. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. See [LICENSE](LICENSE).