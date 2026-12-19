//! `src/generated/minikv.rs` is the code that tonic-build generates from
//! `proto/kv.proto`. It is committed so that building minikv does not need
//! `protoc`; this test regenerates it and fails if the two differ.
//!
//! `make proto` rewrites the file: it runs this test with
//! `MINIKV_UPDATE_PROTO=1`.

use std::fs;
use std::path::Path;

const COMMITTED: &str = "src/generated/minikv.rs";

#[test]
fn generated_code_matches_the_proto_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = tempfile::tempdir().unwrap();
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .out_dir(out.path())
        .compile_protos(&[root.join("proto/kv.proto")], &[root.join("proto")])
        .unwrap();
    let generated = fs::read_to_string(out.path().join("minikv.rs")).unwrap();
    let committed_path = root.join(COMMITTED);

    if std::env::var_os("MINIKV_UPDATE_PROTO").is_some() {
        fs::write(&committed_path, &generated).unwrap();
        return;
    }

    let committed = fs::read_to_string(&committed_path).unwrap_or_default();
    assert!(
        committed == generated,
        "{} is not the code generated from proto/kv.proto: run `make proto`",
        COMMITTED
    );
}
