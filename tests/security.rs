//! What a node refuses: a request without the token, a body over the limit,
//! a key over the limit,
//! plain HTTP, a gRPC client without a certificate signed by the CA, and a
//! start without TLS files or with a short token.

mod support;

use minikv::proto::ReadIndexRequest;
use minikv::proto::coordinator_internal_client::CoordinatorInternalClient;
use reqwest::StatusCode;
use std::fs;
use support::{Certs, Cluster, TOKEN, cli_with_env, stderr};
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_but_the_health_checks_needs_the_token() {
    let cluster = Cluster::start(1);
    cluster.wait_ready(1).await;
    let anonymous = cluster.certs.client(None);
    let wrong = cluster.certs.client(Some("wrong-token-0123456789abcdef"));

    for (method, path) in [
        (reqwest::Method::GET, "/admin/status"),
        (reqwest::Method::GET, "/metrics"),
        (reqwest::Method::GET, "/key"),
        (reqwest::Method::PUT, "/key"),
        (reqwest::Method::DELETE, "/key"),
        (reqwest::Method::PUT, "/s3/bucket/key"),
        (reqwest::Method::POST, "/internal/volumes/heartbeat"),
    ] {
        for client in [&anonymous, &wrong] {
            let response = client
                .request(method.clone(), cluster.url(path))
                .body("value")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{} {}",
                method,
                path
            );
            assert_eq!(
                response.headers()["www-authenticate"],
                "Bearer",
                "{} {}",
                method,
                path
            );
        }
    }
    // Nothing was written by the refused requests.
    let read = cluster
        .client
        .get(cluster.url("/key"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::NOT_FOUND);

    for path in ["/health/live", "/health/ready"] {
        let response = anonymous.get(cluster.url(path)).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{}", path);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_over_the_limit_is_refused_with_413() {
    let cluster = Cluster::start_with(1, &["--max-value-bytes", "1024"]);
    cluster.wait_ready(1).await;

    let at_limit = cluster
        .client
        .put(cluster.url("/at-limit"))
        .body(vec![b'a'; 1024])
        .send()
        .await
        .unwrap();
    assert!(at_limit.status().is_success(), "{}", at_limit.status());

    for path in ["/over-limit", "/s3/bucket/over-limit"] {
        let over = cluster
            .client
            .put(cluster.url(path))
            .body(vec![b'a'; 1025])
            .send()
            .await
            .unwrap();
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE, "{}", path);
    }
    let read = cluster
        .client
        .get(cluster.url("/over-limit"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_over_the_limit_is_refused_with_400() {
    let cluster = Cluster::start(1);
    cluster.wait_ready(1).await;

    let at_limit = format!("/{}", "k".repeat(minikv::common::MAX_KEY_BYTES));
    let response = cluster
        .client
        .put(cluster.url(&at_limit))
        .body("value")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());

    let over_limit = format!("/{}", "k".repeat(minikv::common::MAX_KEY_BYTES + 1));
    let s3_over_limit = format!("/s3/bucket/{}", "k".repeat(minikv::common::MAX_KEY_BYTES));
    for path in [&over_limit, &s3_over_limit] {
        for method in [
            reqwest::Method::PUT,
            reqwest::Method::GET,
            reqwest::Method::DELETE,
        ] {
            let response = cluster
                .client
                .request(method.clone(), cluster.url(path))
                .body("value")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{}", method);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_gets_no_answer() {
    let cluster = Cluster::start(0);
    cluster.wait_ready(0).await;
    let plain = reqwest::Client::new();
    let url = cluster.url("/health/live").replace("https://", "http://");
    let answer = plain.get(url).send().await;
    assert!(
        answer
            .as_ref()
            .map(|r| !r.status().is_success())
            .unwrap_or(true),
        "{:?}",
        answer
    );
}

async fn read_index(cluster: &Cluster, identity: Option<Identity>) -> Result<(), String> {
    let ca = Certificate::from_pem(fs::read(cluster.certs.ca()).unwrap());
    let mut tls = ClientTlsConfig::new().ca_certificate(ca);
    if let Some(identity) = identity {
        tls = tls.identity(identity);
    }
    let channel = Endpoint::from_shared(format!("https://{}", cluster.grpc))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect()
        .await
        .map_err(|e| format!("connect: {:?}", e))?;
    CoordinatorInternalClient::new(channel)
        .read_index(ReadIndexRequest {})
        .await
        .map(|_| ())
        .map_err(|e| format!("rpc: {:?}", e))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_requires_a_client_certificate_signed_by_the_ca() {
    let cluster = Cluster::start(0);
    cluster.wait_ready(0).await;
    let node_identity = |certs: &Certs, name: &str| {
        Identity::from_pem(
            fs::read(certs.dir.join(format!("{}.pem", name))).unwrap(),
            fs::read(certs.dir.join(format!("{}-key.pem", name))).unwrap(),
        )
    };

    // A certificate signed by the cluster CA is accepted.
    let output = cli_with_env(
        &[
            "certs",
            "--out",
            cluster.certs.dir.to_str().unwrap(),
            "client",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    read_index(&cluster, Some(node_identity(&cluster.certs, "client")))
        .await
        .unwrap();

    // No certificate, or one signed by another CA, is refused.
    assert!(read_index(&cluster, None).await.is_err());
    let other = tempfile::tempdir().unwrap();
    let other_certs = Certs::create(other.path(), &["intruder"]);
    assert!(
        read_index(&cluster, Some(node_identity(&other_certs, "intruder")))
            .await
            .is_err()
    );
}

#[test]
fn a_node_does_not_start_without_tls_files_or_with_a_short_token() {
    let output = cli_with_env(&["coordinator", "--id", "c"], &[]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--tls-cert"),
        "{}",
        stderr(&output)
    );

    let dir = tempfile::tempdir().unwrap();
    let certs = Certs::create(dir.path(), &["c"]);
    let mut env = certs.node_env("c");
    for (key, value) in env.iter_mut() {
        if key == "MINIKV_TOKEN" {
            *value = "short".into();
        }
    }
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let output = cli_with_env(
        &[
            "coordinator",
            "--id",
            "c",
            "--db",
            dir.path().join("db").to_str().unwrap(),
        ],
        &env,
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("at least 16"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains(TOKEN));
}
