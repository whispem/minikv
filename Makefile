.PHONY: help check fmt-check clippy doc-check test proto serve bench clean

help:
	@echo "make check   - the checks of the CI: fmt-check, clippy, doc-check, test"
	@echo "make proto   - regenerate src/generated/minikv.rs from proto/kv.proto"
	@echo "make serve   - start a local cluster: 3 coordinators, 3 volumes"
	@echo "make bench   - run the benchmark scenarios"
	@echo "make clean   - delete the build artifacts and the local cluster data"

check: fmt-check clippy doc-check test

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --locked --all-targets --all-features -- -D warnings

doc-check:
	RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --all-features

test:
	cargo test --locked --release

proto:
	MINIKV_UPDATE_PROTO=1 cargo test --locked --test generated_proto

serve:
	bash ./scripts/serve.sh 3 3

bench:
	bash ./bench/run_all.sh

clean:
	cargo clean
	rm -rf coord-data/ vol*-data/ vol*-wal/ data/
