#!/usr/bin/env bash
# The pinned 0.11 tree ships the full benchmark reader.
set -euo pipefail
base="$GITHUB_WORKSPACE/baseline11"
test "$(git -C "$base" rev-parse HEAD)" = daf1fe2cf4a5b6e80c8e839dbeec09000d926268
out="$PWD/target/suite/sift11"
mkdir -p "$out"
cargo build --locked --release --manifest-path "$base/Cargo.toml" \
  --target-dir "$base/target" --example benchmark_reader
install -m 755 "$base/target/release/examples/benchmark_reader" "$out/benchmark_reader"
