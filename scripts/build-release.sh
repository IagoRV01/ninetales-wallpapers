#!/usr/bin/env bash
# Build release archives in dist/: x86_64 binaries, source and SHA-256 sums.
set -Eeuo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name="ninetales-wallpapers-$version"
rm -rf dist && mkdir -p "dist/$name-x86_64-linux"
cargo build --release --locked
cp target/release/ninetales-wallpapers target/release/ninetales-wallpapers-gui \
   README.md LICENSE THIRD_PARTY_NOTICES.md CHANGELOG.md "dist/$name-x86_64-linux/"
tar -C dist -czf "dist/$name-x86_64-linux.tar.gz" "$name-x86_64-linux"
rm -rf "dist/$name-x86_64-linux"
# Tracked files only: no local state, logs, Steam data or build output.
git archive --format=tar.gz --prefix="$name/" -o "dist/$name.tar.gz" HEAD
(cd dist && sha256sum ./*.tar.gz > SHA256SUMS)
ls -l dist
