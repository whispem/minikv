//! Load generator: runs one scenario against a running cluster and prints
//! the throughput and the latencies it measured.
//!
//! ```bash
//! make serve   # in another terminal
//! export MINIKV_TLS_CA=./data/certs/ca.pem MINIKV_TOKEN=$(cat ./data/token)
//! cargo run --release --locked --example bench -- --op put --value-bytes 1024
//! ```
//!
//! Writes go to the leader, found with `/admin/status`. Reads spread over
//! every coordinator given. A `get` scenario first writes the keys it reads.

use anyhow::{Context, bail};
use clap::{Parser, ValueEnum};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Op {
    Put,
    Get,
}

#[derive(Parser)]
struct Args {
    #[arg(long, value_enum)]
    op: Op,

    /// HTTPS addresses of the coordinators, separated by commas.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "https://127.0.0.1:8000,https://127.0.0.1:8002,https://127.0.0.1:8004"
    )]
    coordinators: Vec<String>,

    /// Requests in flight at the same time.
    #[arg(long, default_value_t = 16)]
    clients: usize,

    /// Length of the measurement, in seconds.
    #[arg(long, default_value_t = 20)]
    seconds: u64,

    #[arg(long, default_value_t = 1024)]
    value_bytes: usize,

    /// Keys written before a `get` scenario, and read in turn.
    #[arg(long, default_value_t = 1000)]
    keys: usize,

    #[arg(long, env = "MINIKV_TLS_CA")]
    tls_ca: std::path::PathBuf,

    #[arg(long, env = "MINIKV_TOKEN", hide_env_values = true)]
    token: String,
}

struct Target {
    client: reqwest::Client,
    authorization: String,
}

impl Target {
    async fn put(&self, url: &str, value: Vec<u8>) -> anyhow::Result<()> {
        let response = self
            .client
            .put(url)
            .header("authorization", &self.authorization)
            .body(value)
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("PUT {}: {}", url, response.status());
        }
        Ok(())
    }

    async fn get(&self, url: &str) -> anyhow::Result<usize> {
        let response = self
            .client
            .get(url)
            .header("authorization", &self.authorization)
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("GET {}: {}", url, response.status());
        }
        Ok(response.bytes().await?.len())
    }
}

async fn leader(target: &Target, coordinators: &[String]) -> anyhow::Result<String> {
    for url in coordinators {
        let status = target
            .client
            .get(format!("{}/admin/status", url))
            .header("authorization", &target.authorization)
            .send()
            .await;
        if let Ok(response) = status
            && let Ok(text) = response.text().await
            && let Ok(body) = serde_json::from_str::<serde_json::Value>(&text)
            && body["is_leader"] == serde_json::Value::Bool(true)
        {
            return Ok(url.clone());
        }
    }
    bail!("no coordinator says it is the leader")
}

fn percentile(sorted: &[u64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * fraction).round() as usize;
    sorted[index] as f64 / 1000.0
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let ca = std::fs::read(&args.tls_ca)
        .with_context(|| format!("cannot read {}", args.tls_ca.display()))?;
    let target = Arc::new(Target {
        client: minikv::common::tls::https_client(&ca, Duration::from_secs(30))?,
        authorization: format!("Bearer {}", args.token),
    });
    let leader = leader(&target, &args.coordinators).await?;
    let value: Vec<u8> = (0..args.value_bytes).map(|i| (i % 251) as u8).collect();
    let run = format!("{:08x}", rand::random::<u32>());

    if let Op::Get = args.op {
        for i in 0..args.keys {
            target
                .put(&format!("{}/bench-{}-{}", leader, run, i), value.clone())
                .await?;
        }
    }

    let deadline = Instant::now() + Duration::from_secs(args.seconds);
    let errors = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let tasks: Vec<_> = (0..args.clients)
        .map(|client| {
            let (target, value, errors) = (target.clone(), value.clone(), errors.clone());
            let (leader, coordinators, run) =
                (leader.clone(), args.coordinators.clone(), run.clone());
            let (op, keys) = (args.op, args.keys);
            tokio::spawn(async move {
                let mut latencies = Vec::new();
                let mut n = 0usize;
                while Instant::now() < deadline {
                    let begin = Instant::now();
                    let result = match op {
                        Op::Put => {
                            let url = format!("{}/bench-{}-c{}-{}", leader, run, client, n);
                            target.put(&url, value.clone()).await
                        }
                        Op::Get => {
                            let i = (client * 7919 + n) % keys;
                            let base = &coordinators[(client + n) % coordinators.len()];
                            let url = format!("{}/bench-{}-{}", base, run, i);
                            target.get(&url).await.map(|_| ())
                        }
                    };
                    match result {
                        Ok(()) => latencies.push(begin.elapsed().as_micros() as u64),
                        Err(_) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    n += 1;
                }
                latencies
            })
        })
        .collect();
    let mut latencies = Vec::new();
    for task in tasks {
        latencies.extend(task.await?);
    }
    let elapsed = started.elapsed().as_secs_f64();
    latencies.sort_unstable();

    println!(
        "op={:?} value_bytes={} clients={} seconds={:.1} ok={} errors={} ops_per_s={:.0} \
         mib_per_s={:.2} p50_ms={:.2} p99_ms={:.2} max_ms={:.2}",
        args.op,
        args.value_bytes,
        args.clients,
        elapsed,
        latencies.len(),
        errors.load(Ordering::Relaxed),
        latencies.len() as f64 / elapsed,
        latencies.len() as f64 * args.value_bytes as f64 / elapsed / 1_048_576.0,
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.99),
        latencies.last().copied().unwrap_or(0) as f64 / 1000.0,
    );
    Ok(())
}
