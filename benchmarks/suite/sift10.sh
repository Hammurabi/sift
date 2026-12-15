#!/usr/bin/env bash
# The pinned 0.10 tree ships the full benchmark reader.
set -euo pipefail
base="$GITHUB_WORKSPACE/baseline10"
test "$(git -C "$base" rev-parse HEAD)" = 0f16f31b8132fc962c765cfffb4df1162076e29e
out="$PWD/target/suite/sift10"
mkdir -p "$out"
cargo build --locked --release --manifest-path "$base/Cargo.toml" \
  --target-dir "$base/target" --example benchmark_reader
install -m 755 "$base/target/release/examples/benchmark_reader" "$out/benchmark_reader"
