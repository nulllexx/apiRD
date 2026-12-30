#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -sm) == 'Darwin arm64' ]] || { echo 'Run on Apple silicon without Rosetta' >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
out="$work/release"
mkdir "$out"

rustc -vV | grep -Fx 'host: aarch64-apple-darwin'
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/src/target}"
cargo build --manifest-path src/Cargo.toml --release --locked --bins
install -m 755 "$CARGO_TARGET_DIR/release/api-rd" "$out/api-rd"
lipo "$out/api-rd" -verify_arch arm64
install -m 755 "$CARGO_TARGET_DIR/release/mc-control" "$out/mc-control"
lipo "$out/mc-control" -verify_arch arm64
cp -R src/private "$out/private"
test -s "$out/private/rdadmin.html"

COPYFILE_DISABLE=1 tar -czf "$work/api-rd-macos-arm64.tar.gz" -C "$out" .
mv "$work/api-rd-macos-arm64.tar.gz" .
