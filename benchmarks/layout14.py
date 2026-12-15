"""Compare snapshot layouts on XQuAD in corpus order and after a fixed shuffle.

Run python3 -I benchmarks/layout14.py target/release/sift [local_xquad_dir].
XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0, https://github.com/google-deepmind/xquad
"""
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tensor13 import dataset

SEED = 42
STEPS = 1800
BITS = 255


def measure(exe, docs):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        src = root / "input.jsonl"
        src.write_text("".join(json.dumps(doc) + "\n" for doc in docs), encoding="utf8")

        def call(store, *args):
            cmd = [exe, "--dir", root / store, "tensor", *args]
            return json.loads(subprocess.check_output(cmd, env=env, timeout=120))

        def build(store, steps):
            info = call(store, "build", src, "--bits", str(BITS), "--steps", str(steps))
            assert info["bytes"] == (root / store / "tensor.sft").stat().st_size
            assert info["verified_bodies"] == info["snapshot"]["documents"] == len(docs)
            return info

        # A physical source-only build independently checks the file-level
        # delta, including any compressed ordinal map in the selected groups.
        control = build("control", 0)
        info = build("trial", STEPS)
        sizes = dict(source=info["source_order_bytes"], geometry=info["proposed_order_bytes"],
                     clustered=info["clustered_order_bytes"])
        assert all(isinstance(size, int) and size > 0 for size in sizes.values())
        assert sizes["source"] == control["source_order_bytes"]
        assert info["layout_method"] == min(sizes, key=sizes.get)
        assert control["bytes"] - info["bytes"] == sizes["source"] - min(sizes.values())
        checked = call("trial", "check")
        assert checked["integrity"] == "ok" and checked["snapshot"] == info["snapshot"]
        for i in (0, 15, 16, len(docs) // 2, len(docs) - 1):
            page = call("trial", "read", str(i))
            assert page["id"] == i and all(page[k] == v for k, v in docs[i].items())
        report = {k: info[k] for k in ("bytes", "source_order_bytes", "proposed_order_bytes",
                                        "clustered_order_bytes", "layout_method", "verified_bodies")}
        report["source_snapshot_bytes"] = control["bytes"]
        report["saved_vs_013_bytes"] = min(sizes["source"], sizes["geometry"]) - min(sizes.values())
        return report


def experiment(exe, lang, local):
    rows, _ = dataset(lang, local)
    # Keep URL and text paired when changing the input ordinals.
    docs = [dict(url=f"https://xquad.example/{i}", title="record", text=p["context"])
            for i, p in enumerate(rows)]
    result = dict(lang=lang, seed=SEED, bits=BITS, steps=STEPS, natural=measure(exe, docs))
    random.Random(SEED).shuffle(docs)
    result["shuffled"] = measure(exe, docs)
    print("GEOMETRY14 " + json.dumps(result, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    for language in ("en", "ar"):
        experiment(Path(sys.argv[1]).resolve(), language, Path(sys.argv[2]) if len(sys.argv) > 2 else None)
