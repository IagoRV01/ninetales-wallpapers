#!/usr/bin/env bash
# Build the release binaries and install them for the current user (no sudo).
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
command -v cargo >/dev/null || { echo 'Install Rust first: https://rustup.rs' >&2; exit 1; }
cargo build --release --locked
exec ./target/release/ninetales-wallpapers install
