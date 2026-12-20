#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

# Install the upgrade command locally, outside the application's dependency tree.
tools="$PWD/target/tools"
export PATH="$tools/bin:$PATH"
cargo install cargo-edit --locked --no-default-features --features upgrade \
    --bin cargo-upgrade --root "$tools"

# Update manifest requirements (including major versions), then the full lockfile.
cargo upgrade --incompatible --pinned
cargo update
cargo test --workspace --all-features --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
