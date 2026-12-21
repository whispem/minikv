.PHONY: help check fmt-check clippy doc-check test fuzz bench proto serve clean

help:
	@echo "make check   - the checks of the CI: fmt-check, clippy, doc-check, test"
	@echo "make fuzz    - run each fuzz target for FUZZ_TIME seconds (60), with nightly Rust"
	@echo "make bench   - measure a cluster started with make serve, 20 s per scenario"
	@echo "make proto   - regenerate src/generated/minikv.rs from proto/kv.proto"
	@echo "make serve   - start a local cluster: 3 coordinators, 3 volumes"
	@echo "make clean   - delete the build artifacts and the local cluster data"

check: fmt-check clippy doc-check test

fmt-check:
	cargo fmt --all -- --check
	cargo fmt --manifest-path fuzz/Cargo.toml -- --check

clippy:
	cargo clippy --locked --all-targets --all-features -- -D warnings

doc-check:
	RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features

test:
	cargo test --locked --release

FUZZ_TIME ?= 60
FUZZ_TARGETS = raft_storage raft_command volume_store client_input backup_file

fuzz:
	for target in $(FUZZ_TARGETS); do \
		cargo +nightly fuzz run --debug-assertions $$target -- -max_total_time=$(FUZZ_TIME) || exit 1; \
	done

BENCH = cargo run --release --locked --example bench --
BENCH_ENV = MINIKV_TLS_CA=./data/certs/ca.pem MINIKV_TOKEN=$$(cat ./data/token)

bench:
	$(BENCH_ENV) $(BENCH) --op put --value-bytes 1024
	$(BENCH_ENV) $(BENCH) --op get --value-bytes 1024 --keys 1000
	$(BENCH_ENV) $(BENCH) --op put --value-bytes 1048576
	$(BENCH_ENV) $(BENCH) --op get --value-bytes 1048576 --keys 100

proto:
	MINIKV_UPDATE_PROTO=1 cargo test --locked --test generated_proto

serve:
	bash ./scripts/serve.sh 3 3

clean:
	cargo clean
	rm -rf data/
