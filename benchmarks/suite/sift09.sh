#!/usr/bin/env bash
# Build the pinned old source with only the fixture driver and a public
# accessor delegating to the old release's own display decoder.
set -euo pipefail
base="$GITHUB_WORKSPACE/baseline"
template="$GITHUB_WORKSPACE/baseline10"
test "$(git -C "$base" rev-parse HEAD)" = 41fe4f1c7b49573e364aa1dc8c53fbf227a099de
test "$(git -C "$template" rev-parse HEAD)" = 0f16f31b8132fc962c765cfffb4df1162076e29e
out="$PWD/target/suite/sift09"
mkdir -p "$out" "$base/examples"
python3 -I - "$base" "$template" <<'PY'
from pathlib import Path
import sys
base, template = map(Path, sys.argv[1:])
source = (template / "examples/benchmark_reader.rs").read_text()
start = source.index("    sift::tokens::configure(")
end = source.index("    let tier =", start)
(base / "examples/benchmark_reader.rs").write_text(source[:start] + source[end:])
accessor = (template / "src/store.rs").read_text()
start = accessor.index("    pub fn retained(")
end = accessor.index("\n    }", start) + len("\n    }")
path = base / "src/store.rs"
if "pub fn retained(" not in path.read_text():
    with path.open("a") as out:
        out.write("\nimpl Store {\n" + accessor[start:end] + "\n}\n")
PY
cargo build --locked --release --manifest-path "$base/Cargo.toml" \
  --target-dir "$base/target" --example benchmark_reader
install -m 755 "$base/target/release/examples/benchmark_reader" "$out/benchmark_reader"
