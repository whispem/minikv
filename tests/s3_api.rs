//! The S3-compatible routes: objects are written, overwritten, read back and
//! missing ones answer 404.

mod support;

use reqwest::StatusCode;
use support::Cluster;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objects_are_written_overwritten_and_read_back() {
    let cluster = Cluster::start(1);
    cluster.wait_ready(1).await;
    let client = &cluster.client;

    for (key, value) in [
        ("hello.txt", "Hello, S3!"),
        ("obj1.txt", "foo"),
        ("obj2.txt", "bar"),
    ] {
        let put = client
            .put(cluster.url(&format!("/s3/testbucket/{}", key)))
            .body(value)
            .send()
            .await
            .unwrap();
        assert!(put.status().is_success(), "PUT {}: {}", key, put.status());
    }
    let overwrite = client
        .put(cluster.url("/s3/testbucket/hello.txt"))
        .body("second")
        .send()
        .await
        .unwrap();
    assert!(overwrite.status().is_success());

    for (key, value) in [
        ("hello.txt", "second"),
        ("obj1.txt", "foo"),
        ("obj2.txt", "bar"),
    ] {
        let get = client
            .get(cluster.url(&format!("/s3/testbucket/{}", key)))
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK, "GET {}", key);
        assert_eq!(get.text().await.unwrap(), value, "GET {}", key);
    }

    let missing = client
        .get(cluster.url("/s3/testbucket/notfound.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}
