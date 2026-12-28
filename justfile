# Build both the Rust library and the CLI from the local Cargo cache.
build:
    cargo build --offline --locked --lib --bin mag

# Run all unit tests, integration tests and doctests.
test:
    mkdir -p tmp
    TMPDIR="$PWD/tmp" cargo test --offline --locked

check: test
    cargo fmt --all -- --check

# Test editor highlighting against the same MAG programs as the compiler.
check-tree-sitter:
    #!/bin/sh
    set -eu
    mkdir -p tmp/tree-sitter-cache
    export TMPDIR="$PWD/tmp" XDG_CACHE_HOME="$PWD/tmp/tree-sitter-cache"
    cd tree-sitter-mag
    tree-sitter generate --js-runtime native
    tree-sitter test
    awk '/^```mag$/ { code=1; next } /^```$/ && code { exit } code' \
        '../book/01. core/00. MAG in Five Minutes.md' > "$XDG_CACHE_HOME/guide.mag"
    test -s "$XDG_CACHE_HOME/guide.mag"
    tree-sitter parse -q -s '../examples/**/*.mag' '../lib/**/*.mag' "$XDG_CACHE_HOME/guide.mag"
