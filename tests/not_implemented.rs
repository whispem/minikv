//! Requests for features that minikv does not have fail explicitly instead of
//! storing anything.

mod support;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use support::{Cluster, json};

fn body(feature: &str, roadmap: &str) -> Value {
    json!({ "error": "not implemented", "feature": feature, "roadmap": roadmap })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ttl_header_is_rejected_and_nothing_is_stored() {
    let cluster = Cluster::start(1);
    cluster.wait_ready(1).await;

    for (method, path) in [
        (Method::PUT, "/s3/demo/short-lived.txt"),
        (Method::PUT, "/short-lived"),
        (Method::POST, "/short-lived-post"),
    ] {
        let response = cluster
            .client
            .request(method.clone(), cluster.url(path))
            .header("X-Minikv-TTL", "60")
            .body("value")
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "{} {}",
            method,
            path
        );
        let answer = json(response).await;
        assert_eq!(answer, body("ttl", "unscheduled"));

        let read = cluster.client.get(cluster.url(path)).send().await.unwrap();
        assert_eq!(read.status(), StatusCode::NOT_FOUND, "{} was stored", path);
    }

    // The same write without the header succeeds: only the TTL is refused.
    let response = cluster
        .client
        .put(cluster.url("/s3/demo/kept.txt"))
        .body("value")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_batch_and_transaction_routes_answer_410_and_store_nothing() {
    let cluster = Cluster::start(1);
    cluster.wait_ready(1).await;

    for (method, route) in [
        (Method::POST, "batch"),
        (Method::POST, "transaction"),
        (Method::PUT, "batch"),
    ] {
        let response = cluster
            .client
            .request(method.clone(), cluster.url(&format!("/{}", route)))
            .body(r#"{"ops":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GONE, "{} /{}", method, route);
        assert_eq!(
            json(response).await,
            json!({ "error": format!("/{} was removed in 3.0.0", route) })
        );

        let read = cluster
            .client
            .get(cluster.url(&format!("/{}", route)))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read.status(),
            StatusCode::NOT_FOUND,
            "/{} was stored",
            route
        );
    }
}
