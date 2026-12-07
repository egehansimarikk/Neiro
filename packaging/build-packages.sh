#!/usr/bin/env bash
# Build the .deb, .rpm and portable .tar.gz into dist/. The asset names are what the self-updater
# looks for (src/linux/update.rs). Needs cargo-deb and cargo-generate-rpm.
set -euo pipefail

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
app_id=io.github.egehansimarikk.Neiro

cargo build --release --locked
mkdir -p dist

cargo deb --no-build --output "dist/neiro_${version}_amd64.deb"
cargo generate-rpm --output "dist/neiro-${version}-1.x86_64.rpm"

name="neiro-${version}-x86_64"
staging="target/tarball/${name}"
rm -rf "$staging"
install -Dm755 target/release/neiro "$staging/neiro"
install -Dm644 "packaging/${app_id}.desktop" "$staging/${app_id}.desktop"
install -Dm644 "packaging/${app_id}.svg" "$staging/${app_id}.svg"
install -Dm755 packaging/install.sh "$staging/install.sh"
install -Dm755 packaging/uninstall.sh "$staging/uninstall.sh"
install -Dm644 LICENSE "$staging/LICENSE"
tar -C target/tarball --owner=0 --group=0 -czf "dist/${name}.tar.gz" "$name"
