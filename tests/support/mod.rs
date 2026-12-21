//! Helpers shared by the integration tests that start real processes.
//!
//! Every cluster runs in its own temporary directory, on free ports, and its
//! processes are killed when the cluster is dropped.

#![allow(dead_code)]

use reqwest::Client;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const BIN: &str = env!("CARGO_BIN_EXE_minikv");

/// Token of the clusters that the tests start.
pub const TOKEN: &str = "test-token-0123456789abcdef";

/// A CA and node certificates written by `minikv certs`.
pub struct Certs {
    pub dir: PathBuf,
}

impl Certs {
    /// Runs `minikv certs` for `names`, in `dir/certs`.
    pub fn create(dir: &Path, names: &[&str]) -> Self {
        let dir = dir.join("certs");
        let mut args = vec!["certs", "--out", dir.to_str().unwrap()];
        args.extend_from_slice(names);
        let output = cli(&args);
        assert!(output.status.success(), "minikv certs: {}", stderr(&output));
        Self { dir }
    }

    pub fn ca(&self) -> PathBuf {
        self.dir.join("ca.pem")
    }

    /// The `MINIKV_*` variables that give node `name` its TLS files and the
    /// token.
    pub fn node_env(&self, name: &str) -> Vec<(String, String)> {
        let path = |file: String| self.dir.join(file).display().to_string();
        vec![
            ("MINIKV_TLS_CERT".into(), path(format!("{}.pem", name))),
            ("MINIKV_TLS_KEY".into(), path(format!("{}-key.pem", name))),
            ("MINIKV_TLS_CA".into(), path("ca.pem".into())),
            ("MINIKV_TOKEN".into(), TOKEN.into()),
        ]
    }

    /// The `MINIKV_*` variables of the `minikv` client.
    pub fn client_env(&self) -> Vec<(String, String)> {
        vec![
            ("MINIKV_TLS_CA".into(), self.ca().display().to_string()),
            ("MINIKV_TOKEN".into(), TOKEN.into()),
        ]
    }

    /// An HTTPS client that trusts the CA and, with `token`, sends it.
    pub fn client(&self, token: Option<&str>) -> Client {
        let ca = reqwest::Certificate::from_pem(&fs::read(self.ca()).unwrap()).unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(token) = token {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", token).parse().unwrap(),
            );
        }
        Client::builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            .default_headers(headers)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }
}

static USED_PORTS: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

/// A TCP port that is free now and that no other test of this binary got.
pub fn free_port() -> u16 {
    let mut used = USED_PORTS.lock().unwrap();
    let used = used.get_or_insert_with(HashSet::new);
    loop {
        let port = 20_000 + (rand::random::<u16>() % 12_000);
        if used.contains(&port) || TcpListener::bind(("127.0.0.1", port)).is_err() {
            continue;
        }
        used.insert(port);
        return port;
    }
}

/// Runs the `minikv` CLI with `args` and returns its output.
///
/// `RUST_BACKTRACE` is set, as in CI, to check that errors stay short.
pub fn cli(args: &[&str]) -> Output {
    cli_with_env(args, &[])
}

/// Keeps the `MINIKV_*` variables of the test environment away from the
/// `minikv` processes, since each option reads one.
pub fn remove_minikv_env(command: &mut Command) {
    for (key, _) in std::env::vars() {
        if key.starts_with("MINIKV_") {
            command.env_remove(key);
        }
    }
}

/// Runs the `minikv` binary with `args` and the `MINIKV_*` variables of
/// `env` only.
pub fn cli_with_env(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(BIN);
    remove_minikv_env(&mut command);
    command.args(args).env("RUST_BACKTRACE", "1");
    command.envs(env.iter().copied());
    command.output().expect("cannot run the minikv binary")
}

/// The body of an HTTP answer, decoded as JSON.
pub async fn json(response: reqwest::Response) -> Value {
    let text = response.text().await.expect("cannot read the answer");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({}): {}", e, text))
}

/// The standard error of a finished process, as text.
pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A child process whose output goes to a log file, killed on drop.
pub struct Process {
    name: String,
    binary: &'static str,
    args: Vec<String>,
    dir: PathBuf,
    log: PathBuf,
    env: Vec<(String, String)>,
    child: Option<Child>,
}

impl Process {
    pub fn start(name: &str, binary: &'static str, args: Vec<String>, dir: &Path) -> Self {
        Self::start_with_env(name, binary, args, dir, Vec::new())
    }

    /// Same as [`Process::start`], with these environment variables added.
    pub fn start_with_env(
        name: &str,
        binary: &'static str,
        args: Vec<String>,
        dir: &Path,
        env: Vec<(String, String)>,
    ) -> Self {
        let mut process = Self {
            name: name.to_string(),
            binary,
            args,
            dir: dir.to_path_buf(),
            log: dir.join(format!("{}.log", name)),
            env,
            child: None,
        };
        process.spawn();
        process
    }

    fn spawn(&mut self) {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let log_err = log.try_clone().unwrap();
        let mut command = Command::new(self.binary);
        remove_minikv_env(&mut command);
        let child = command
            .args(&self.args)
            .current_dir(&self.dir)
            .env("RUST_LOG", "info")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {}", self.name, e));
        self.child = Some(child);
    }

    /// Kills the process and waits for it.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Sends `signal` (`STOP`, `CONT`) to the process with kill(1).
    pub fn signal(&self, signal: &str) {
        if let Some(child) = &self.child {
            let status = Command::new("kill")
                .arg(format!("-{}", signal))
                .arg(child.id().to_string())
                .status()
                .unwrap();
            assert!(status.success(), "kill -{} {}", signal, self.name);
        }
    }

    /// Whether the process is started and not stopped with [`Process::stop`].
    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    /// Starts the process if it is not running.
    pub fn start_again(&mut self) {
        if self.child.is_none() {
            self.spawn();
        }
    }

    /// Starts the process again with the same arguments and directory.
    pub fn restart(&mut self) {
        self.stop();
        self.spawn();
    }

    /// Waits up to `timeout` for the process to exit, and returns whether it
    /// exited successfully, or `None` if it is still running.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<bool> {
        let deadline = Instant::now() + timeout;
        let child = self.child.as_mut()?;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status.success());
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Everything the process wrote so far.
    pub fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One coordinator, with a replication factor of 1, and some volume servers.
pub struct Cluster {
    pub certs: Certs,
    pub coordinator: Process,
    pub volumes: Vec<Process>,
    pub volume_urls: Vec<String>,
    pub url: String,
    /// gRPC address of the coordinator, `127.0.0.1:port`.
    pub grpc: String,
    pub client: Client,
    // Dropped last, after the processes.
    pub dir: tempfile::TempDir,
}

impl Cluster {
    pub fn start(volume_count: usize) -> Self {
        Self::start_with(volume_count, &[])
    }

    /// Same as [`Cluster::start`], with more options for the coordinator.
    pub fn start_with(volume_count: usize, coordinator_args: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut names = vec!["coord".to_string()];
        names.extend((0..volume_count).map(|i| format!("vol-{}", i)));
        let certs = Certs::create(
            dir.path(),
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let (http, grpc) = (free_port(), free_port());
        let url = format!("https://127.0.0.1:{}", http);
        let mut args: Vec<String> = vec![
            "coordinator".into(),
            "--id".into(),
            "coord".into(),
            "--bind".into(),
            format!("127.0.0.1:{}", http),
            "--grpc".into(),
            format!("127.0.0.1:{}", grpc),
            "--db".into(),
            dir.path().join("coord").display().to_string(),
            "--replicas".into(),
            "1".into(),
        ];
        args.extend(coordinator_args.iter().map(|a| a.to_string()));
        let coordinator =
            Process::start_with_env("coord", BIN, args, dir.path(), certs.node_env("coord"));

        let mut volumes = Vec::new();
        let mut volume_urls = Vec::new();
        for i in 0..volume_count {
            let (http, grpc) = (free_port(), free_port());
            let name = format!("vol-{}", i);
            let data = dir.path().join(&name);
            volumes.push(Process::start_with_env(
                &name,
                BIN,
                vec![
                    "volume".into(),
                    "--id".into(),
                    name.clone(),
                    "--bind".into(),
                    format!("127.0.0.1:{}", http),
                    "--grpc".into(),
                    format!("127.0.0.1:{}", grpc),
                    "--data".into(),
                    data.join("data").display().to_string(),
                    "--wal".into(),
                    data.join("wal").display().to_string(),
                    "--coordinators".into(),
                    url.clone(),
                    "--heartbeat-ms".into(),
                    "200".into(),
                ],
                dir.path(),
                certs.node_env(&name),
            ));
            volume_urls.push(format!("https://127.0.0.1:{}", http));
        }

        let client = certs.client(Some(TOKEN));
        Self {
            certs,
            coordinator,
            volumes,
            volume_urls,
            url,
            grpc: format!("127.0.0.1:{}", grpc),
            client,
            dir,
        }
    }

    /// Runs the `minikv` client with `args`, the CA and the token.
    pub fn cli(&self, args: &[&str]) -> Output {
        let env = self.certs.client_env();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        cli_with_env(args, &env)
    }

    /// The coordinator URL of `path`, which starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.url, path)
    }

    /// Waits until the coordinator is the leader and sees `volumes` live volumes.
    pub async fn wait_ready(&self, volumes: u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self.status().await;
            let leader = status.as_ref().map(|s| s["is_leader"] == Value::Bool(true));
            let live = status.as_ref().and_then(|s| s["nb_volumes"].as_u64());
            if leader == Some(true) && live == Some(volumes) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cluster not ready (status {:?}), coordinator log:\n{}",
                status,
                self.coordinator.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits until volume `index` answers its health check. After a
    /// restart, the coordinator still counts it as live from its last
    /// heartbeat, before it serves again.
    pub async fn wait_volume_up(&self, index: usize) {
        let url = format!("{}/health", self.volume_urls[index]);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(response) = self.client.get(&url).send().await
                && response.status().is_success()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "volume {} not up, log:\n{}",
                index,
                self.volumes[index].log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The body of `GET /admin/status`, if the coordinator answers.
    pub async fn status(&self) -> Option<Value> {
        let response = self
            .client
            .get(self.url("/admin/status"))
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .ok()?;
        serde_json::from_str(&response.text().await.ok()?).ok()
    }
}

/// Several coordinators, which elect a leader with Raft, and volume servers
/// that send their heartbeats to all of them.
pub struct RaftCluster {
    pub certs: Certs,
    pub coordinators: Vec<Process>,
    pub coordinator_urls: Vec<String>,
    pub volumes: Vec<Process>,
    pub client: Client,
    // Dropped last, after the processes.
    pub dir: tempfile::TempDir,
}

impl RaftCluster {
    pub fn start(coordinator_count: usize, volume_count: usize, replicas: usize) -> Self {
        Self::start_with(coordinator_count, volume_count, replicas, &[])
    }

    /// [`RaftCluster::start`], with `coordinator_args` added to the options
    /// of every coordinator.
    pub fn start_with(
        coordinator_count: usize,
        volume_count: usize,
        replicas: usize,
        coordinator_args: &[&str],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut names: Vec<String> = (0..coordinator_count)
            .map(|i| format!("coord-{}", i))
            .collect();
        names.extend((0..volume_count).map(|i| format!("vol-{}", i)));
        let certs = Certs::create(
            dir.path(),
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        );

        let ports: Vec<(u16, u16)> = (0..coordinator_count)
            .map(|_| (free_port(), free_port()))
            .collect();
        let coordinator_urls: Vec<String> = ports
            .iter()
            .map(|(http, _)| format!("https://127.0.0.1:{}", http))
            .collect();
        let coordinators = ports
            .iter()
            .enumerate()
            .map(|(i, (http, grpc))| {
                let name = format!("coord-{}", i);
                let peers: Vec<String> = ports
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .map(|(_, (_, grpc))| format!("127.0.0.1:{}", grpc))
                    .collect();
                let mut args = vec![
                    "coordinator".into(),
                    "--id".into(),
                    name.clone(),
                    "--bind".into(),
                    format!("127.0.0.1:{}", http),
                    "--grpc".into(),
                    format!("127.0.0.1:{}", grpc),
                    "--db".into(),
                    dir.path().join(&name).display().to_string(),
                    "--peers".into(),
                    peers.join(","),
                    "--replicas".into(),
                    replicas.to_string(),
                ];
                args.extend(coordinator_args.iter().map(|arg| arg.to_string()));
                Process::start_with_env(&name, BIN, args, dir.path(), certs.node_env(&name))
            })
            .collect();

        let volumes = (0..volume_count)
            .map(|i| {
                let name = format!("vol-{}", i);
                let data = dir.path().join(&name);
                let args = vec![
                    "volume".into(),
                    "--id".into(),
                    name.clone(),
                    "--bind".into(),
                    format!("127.0.0.1:{}", free_port()),
                    "--grpc".into(),
                    format!("127.0.0.1:{}", free_port()),
                    "--data".into(),
                    data.join("data").display().to_string(),
                    "--wal".into(),
                    data.join("wal").display().to_string(),
                    "--coordinators".into(),
                    coordinator_urls.join(","),
                    "--heartbeat-ms".into(),
                    "200".into(),
                ];
                Process::start_with_env(&name, BIN, args, dir.path(), certs.node_env(&name))
            })
            .collect();

        let client = certs.client(Some(TOKEN));
        Self {
            certs,
            coordinators,
            coordinator_urls,
            volumes,
            client,
            dir,
        }
    }

    /// The URL of `path`, which starts with `/`, on coordinator `index`.
    pub fn url(&self, index: usize, path: &str) -> String {
        format!("{}{}", self.coordinator_urls[index], path)
    }

    /// The body of `GET /admin/status` on coordinator `index`, if it answers
    /// within a second.
    pub async fn status(&self, index: usize) -> Option<Value> {
        let response = self
            .client
            .get(self.url(index, "/admin/status"))
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .ok()?;
        serde_json::from_str(&response.text().await.ok()?).ok()
    }

    /// The coordinators that answer and say they are the leader.
    pub async fn leaders(&self) -> Vec<usize> {
        let mut leaders = Vec::new();
        for index in 0..self.coordinators.len() {
            if let Some(status) = self.status(index).await
                && status["is_leader"] == Value::Bool(true)
            {
                leaders.push(index);
            }
        }
        leaders
    }

    /// Waits until one coordinator is the leader and sees `volumes` live
    /// volumes, and returns it.
    pub async fn wait_leader(&self, volumes: u64) -> usize {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            for index in self.leaders().await {
                let status = self.status(index).await;
                if status.and_then(|s| s["nb_volumes"].as_u64()) == Some(volumes) {
                    return index;
                }
            }
            assert!(
                Instant::now() < deadline,
                "no leader with {} volumes; logs:\n{}",
                volumes,
                self.coordinators
                    .iter()
                    .map(Process::log)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
