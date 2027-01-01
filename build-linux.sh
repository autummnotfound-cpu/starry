#!/usr/bin/env bash
# Builds Starry for Linux (Jeremy Version) and packs
# dist/Starry-Jeremy-Version-Linux-x86_64.tar.gz.
# Run on Linux (native or in CI) with Rust, pkg-config, libgtk-3-dev,
# libxkbcommon-dev, libx11-dev, libxcb1-dev, libwayland-dev,
# libpipewire-0.3-dev, libspa-0.2-dev, clang and libclang-dev installed.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$root"

cargo build --release --locked

stage="$root/dist/Starry"
rm -rf "$stage"
mkdir -p "$stage"
cp "$root/target/release/Starry" "$stage/Starry"
cp "$root/README.md" "$stage/README.md"
cp "$root/packaging/starry.desktop" "$stage/starry.desktop"

tar -C "$root/dist" -czf "$root/dist/Starry-Jeremy-Version-Linux-x86_64.tar.gz" Starry
ls -lh "$root/dist/Starry-Jeremy-Version-Linux-x86_64.tar.gz"
