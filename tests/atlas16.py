"""Verify independent reopen, evidence offsets, missing columns and corruption."""
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile


def test(root, exe):
    fixture = runpy.run_path(str(Path(__file__).with_name("compile15.py")))
    docs = list(fixture["corpus"]())
    original = {d["url"]: d["text"].encode("utf-8") for d in docs}
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}

    def call(store, *args, flags=None, fail=False):
        proc = subprocess.run([exe, "--dir", root / store, *args], env=env | (flags or {}),
                              capture_output=True, timeout=90)
        err = proc.stderr.decode("utf-8", "replace")
        if fail:
            assert proc.returncode > 0 and "panicked" not in err, (args, err)
            return
        assert proc.returncode == 0, (args, err)
        return json.loads(proc.stdout)

    stream = root / "input.jsonl"
    stream.write_text("".join(json.dumps(d, ensure_ascii=False) + "\n" for d in docs), encoding="utf-8")
    call("source", *fixture["COMPILE"], stream, "--tier", "auto", "--terms", "8192",
         "--layered-evidence", "--deep-evidence", "--atlas-passages", flags=fixture["SPARSE"])
    stream.unlink()
    questions = ["diamond", "غيث", "violet OR indigo", "indigo AND violet",
                 '"violet indigo"', "violet -indigo", "intitle:violet"]
    expected = {}
    for q in questions:
        for strict in (False, True):
            extra = ["--evidence-only"] if strict else []
            page = call("source", "search", "--lexical", "--limit", "10", *extra,
                        "--", q, flags=fixture["PROOFS"])
            expected[q, strict] = fixture["urls"](page)
    profiles = ("complete", "balanced", "compact", "dense", "focus", "passages")
    reports = {}
    for name in profiles:
        reports[name] = call(name, "atlas", "build", root / "source", "--profile", name)
        assert [p.name for p in (root / name).iterdir()] == ["atlas.sft"]
    call("complete", "atlas", "build", root / "source", fail=True)
    shutil.rmtree(root / "source")
    for name in profiles:
        checked = call(name, "atlas", "check")
        assert checked["docs_sha256"] == reports[name]["docs_sha256"]
        assert checked["columns_blake3"] == reports[name]["columns_blake3"]
        assert checked["documents"] == len(docs) and checked["integrity"] == "ok"
        assert checked["bytes"] == (root / name / "atlas.sft").stat().st_size
        page = call(name, "atlas", "search", "violet -neverfound")
        assert page["partial"] and page["missing"] and not page["results"], page
    path = root / "questions.txt"
    path.write_text("\n".join(questions), encoding="utf-8")
    batch = call("complete", "atlas", "audit", path)
    assert batch["queries"] == len(questions)
    for q, result in zip(questions, batch["results"], strict=True):
        assert not result["missing"], (q, result)
        for strict, key in ((False, "urls"), (True, "strict")):
            assert result[key] == expected[q, strict], (q, strict, result[key], expected[q, strict])
    call("complete", "init", fail=True)
    assert not (root / "complete" / "sift.sqlite3").exists()
    for name in profiles:
        for q, output in [("diamond AND neverfound", []),
                          ("diamond OR neverfound", expected["diamond", False])]:
            result = call(name, "atlas", "search", q)
            assert result["partial"] and fixture["urls"](result) == output, (name, q, result)
        page = call(name, "atlas", "search", "--evidence-only", "diamond")
        assert page["results"] and fixture["urls"](page) == expected["diamond", True]
        for hit in page["results"]:
            proof = hit["evidence"]
            assert proof["spans_cover_query"] and proof["match_field"] == "body"
            for span in proof["spans"]:
                start, end = span["start_byte"], span["end_byte"]
                assert original[hit["url"]][start:end] == span["text"].encode("utf-8")
    file = root / "complete" / "atlas.sft"
    data = bytearray(file.read_bytes())
    data[len(data) // 2] ^= 1
    file.write_bytes(data)
    call("complete", "atlas", "check", fail=True)
    file.write_bytes(data[:11])
    call("complete", "atlas", "check", fail=True)
    print("Standalone Atlas snapshots verified")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        test(Path(root), Path(sys.argv[1]).resolve())
