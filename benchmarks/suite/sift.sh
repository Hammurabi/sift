#!/usr/bin/env bash
set -euo pipefail
cargo build --locked --release --example benchmark_reader --target-dir target
