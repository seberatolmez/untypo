# Contributing

Issues and pull requests are welcome. For a wrong or missing suggestion, please include the line you typed, what you expected, and the output of `untypo --version` and `bash --version`.

## Build and test

On Linux with Rust installed:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --target x86_64-unknown-linux-musl
```

On Windows or macOS, run the Linux tests in Docker:

```bash
docker build -f Dockerfile.dev -t untypo-dev .
docker run --rm -v "${PWD}:/workspace" untypo-dev bash -c "cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test"
```

CI also runs these against the release build:

```bash
python3 scripts/smoke_pty.py --bin target/x86_64-unknown-linux-musl/release/untypo
sh scripts/test_install_sh.sh target/x86_64-unknown-linux-musl/release/untypo
```

Clippy rejects `unwrap`, `panic!`, and direct indexing, because a crash would take the user's shell with it.

## Re-record the demos

The GIFs in the README come from the [VHS](https://github.com/charmbracelet/vhs) tapes in `demos/`. After changing a tape, or how suggestions look, record them again. This needs Docker and the Linux x86_64 release build from above:

```bash
sh demos/record.sh
```
