# Benchmarks

Measured on 21 December 2026, on the code of minikv 3.0.0.

## Method

- Cluster: `make serve`, on one machine: 3 coordinators and 3 volumes, every value written on the 3 volumes (`--replicas 3`), TLS and the token on every request, default options.
- Load: `make bench`, from the same machine. It runs `examples/bench.rs` four times, 20 seconds each, with 16 requests in flight:
  - `put`: each request writes a new key, on the leader;
  - `get`: 1000 keys of 1 KiB (100 of 1 MiB) are written first, then read in turn from the 3 coordinators.
- A request is counted when it gets a `2xx`; the latency runs from the send to the end of the body. Latency percentiles are over every counted request.
- Two passes, each on a new cluster with an empty `./data`.

## Machine

- KVM virtual machine, 2 vCPU (Intel Xeon @ 2.30 GHz), 7.8 GiB of memory
- Disk: virtual block device, ext4
- Linux 6.18, Rust 1.97.0, release build

The 6 nodes and the load generator share the 2 vCPU. The figures describe this machine only: they are not a measure of minikv on dedicated hardware.

## Results

| Scenario | Pass | Requests/s | MiB/s | p50 (ms) | p99 (ms) | max (ms) | Errors |
|---|---|---|---|---|---|---|---|
| put 1 KiB | 1 | 1132 | 1.11 | 12.47 | 33.43 | 1364.83 | 3 |
| put 1 KiB | 2 | 1418 | 1.38 | 10.91 | 19.61 | 58.71 | 0 |
| get 1 KiB | 1 | 4049 | 3.95 | 3.79 | 7.61 | 68.52 | 0 |
| get 1 KiB | 2 | 4268 | 4.17 | 3.65 | 6.98 | 72.78 | 0 |
| put 1 MiB | 1 | 133 | 132.84 | 118.01 | 217.03 | 312.75 | 0 |
| put 1 MiB | 2 | 136 | 135.85 | 116.98 | 175.07 | 227.85 | 0 |
| get 1 MiB | 1 | 413 | 412.72 | 34.19 | 98.57 | 174.40 | 0 |
| get 1 MiB | 2 | 435 | 435.40 | 33.64 | 89.82 | 143.93 | 0 |

## What happened

- In pass 1 of `put 1 KiB`, the leader stopped receiving heartbeat answers from a majority in time, stepped down, and was elected again 0.45 s later. The 3 errors and the maximum of 1.36 s come from that election. The election timeout is 300 to 600 ms; with the 2 vCPU busy, the answers came too late. Pass 2 had no election.
- Another pass, run between these two, filled the disk of the machine; its figures are not reported.

## Run it again

```bash
make serve          # in one terminal
make bench          # in another
```

`make bench` prints one line per scenario, with the same fields as the table. `cargo run --release --example bench -- --help` lists the options: clients, duration, value size, keys.
