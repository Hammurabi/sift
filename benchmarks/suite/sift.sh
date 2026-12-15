#!/usr/bin/env bash
set -euo pipefail
cargo build --locked --release --bin sift --example benchmark_reader --target-dir target
