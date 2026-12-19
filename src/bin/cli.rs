//! Command-line client for minikv.
//!
//! `put`, `get` and `delete` talk to a coordinator over HTTP and fail with a
//! non-zero exit code when the coordinator answers with an error.

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "minikv")]
#[command(about = "minikv distributed key-value store CLI")]
#[command(version)]
struct Cli {
    /// HTTP address of a coordinator. Accepted before or after the subcommand.
    #[arg(long, global = true, default_value = minikv::common::config::DEFAULT_COORDINATOR_URL)]
    coordinator: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Store the content of a file under a key
    Put {
        key: String,

        #[arg(long)]
        file: PathBuf,
    },

    /// Read a key, into a file or to standard output
    Get {
        key: String,

        /// File to write the value to. Without it, the value goes to standard output.
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Delete a key
    Delete { key: String },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {:#}", error);
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let coordinator = cli.coordinator.trim_end_matches('/').to_string();
    let url = |key: &str| format!("{}/{}", coordinator, key);

    match cli.command {
        Commands::Put { key, file } => {
            let value =
                std::fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
            let response = reqwest::Client::new()
                .post(url(&key))
                .body(value)
                .send()
                .await
                .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                bail!("PUT {} failed: {}: {}", key, status, body.trim());
            }
            println!("PUT {}: {}", key, status);
        }

        Commands::Get { key, output } => {
            let response = reqwest::get(url(&key))
                .await
                .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                bail!("GET {} failed: {}: {}", key, status, body.trim());
            }
            let value = response
                .bytes()
                .await
                .with_context(|| format!("cannot read the value of {}", key))?;
            match output {
                Some(path) => {
                    std::fs::write(&path, &value)
                        .with_context(|| format!("cannot write {}", path.display()))?;
                    println!(
                        "GET {}: {} bytes written to {}",
                        key,
                        value.len(),
                        path.display()
                    );
                }
                None => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&value)?;
                    stdout.flush()?;
                }
            }
        }

        Commands::Delete { key } => {
            let response = reqwest::Client::new()
                .delete(url(&key))
                .send()
                .await
                .with_context(|| format!("cannot reach the coordinator at {}", coordinator))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                bail!("DELETE {} failed: {}: {}", key, status, body.trim());
            }
            println!("DELETE {}: {}", key, status);
        }
    }

    Ok(())
}
