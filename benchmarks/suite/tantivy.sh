#!/usr/bin/env bash
# Give the benchmark its own manifest, lock file and build directory.
set -euo pipefail
out="$PWD/target/suite/tantivy"
mkdir -p "$out"
cp benchmarks/suite/SuiteTantivy.rs "$out/"
cp benchmarks/suite/tantivy.toml "$out/Cargo.toml"
cargo build --release --manifest-path "$out/Cargo.toml" --target-dir "$out/build"
sha256sum "$out/Cargo.lock" "$out/build/release/suite-tantivy"
