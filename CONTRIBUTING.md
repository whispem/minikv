# Contributing to minikv

minikv has one author, and it stays that way: pull requests of code are not accepted, and they will be closed.

Bug reports and questions are welcome.

## Report a bug

Open an issue at https://github.com/whispem/minikv/issues with:

- the minikv version (`minikv --version`) and the operating system;
- the commands you ran, or the requests you sent;
- what you expected, and what happened, with the logs of the nodes involved.

A report that names a release, a commit or a test that fails is the easiest to reproduce.

## Ask a question

Open an issue with the question. Questions about how minikv works, about its design choices or about the book "Scripta manent" are all welcome.

## Security

Do not report a vulnerability in a public issue. Write to contact.whispem@gmail.com instead.

## Build and test

To reproduce a bug or check a fix locally:

- Rust (the version is pinned in `rust-toolchain.toml`);
- a C/C++ toolchain, because RocksDB is built from source: the Xcode Command Line Tools on macOS, `build-essential` and `clang` on Debian and Ubuntu;
- the Protocol Buffers compiler (`protoc`), for the tests only: `brew install protobuf` on macOS, `sudo apt-get install protobuf-compiler` on Debian and Ubuntu.

```bash
git clone https://github.com/whispem/minikv
cd minikv
make check
```

`make check` runs the same checks as the CI: formatting, clippy, rustdoc and the tests, with `--locked`.

`src/generated/minikv.rs` is generated from `proto/kv.proto` and committed, so building minikv does not need `protoc`. After a change to `proto/kv.proto`, or an upgrade of tonic or prost, `make proto` regenerates it; `tests/generated_proto.rs` fails until then.
