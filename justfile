# Build both the Rust library and the CLI from the local Cargo cache.
build:
    cargo build --offline --locked --lib --bin mag

# Run all unit tests, integration tests and doctests.
test:
    mkdir -p tmp
    TMPDIR="$PWD/tmp" cargo test --offline --locked

check: test
    cargo fmt --all -- --check
