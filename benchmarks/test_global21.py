"""Offline sampling, identity, checkpoint and query checks for the global WET trial."""
import io
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
from unittest import TestCase, main
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import global21 as trial


class GlobalTest(TestCase):
    def test_select_different_objects(self):
        names = [trial.OBJECT.replace("00739.", f"{i:05}.") for i in range(10)]
        files = [trial.OBJECT, *names]
        stream = io.BytesIO("\n".join(files).encode())
        denied = {trial.OBJECT, names[0]}
        pool = trial.objects(stream, denied)
        self.assertEqual(set(pool), set(names[1:]))
        self.assertEqual(pool, trial.objects(io.BytesIO("\n".join(reversed(files)).encode()), denied))

    def test_short_object_does_not_consume_keys(self):
        def fake_select(previous, tmp, file, urls, bodies, info):
            urls.add("example")
            bodies.add("digest")
            yield b"body", ("example", "digest")
        urls, bodies = set(), set()
        with tempfile.TemporaryDirectory() as work, patch.object(trial.wet, "download", return_value="hash"), \
                patch.object(trial.wet, "select", fake_select):
            root = Path(work)
            self.assertEqual(trial.choose(root, None, "path", urls, bodies, root / "batch", {}), [])
            self.assertEqual((urls, bodies), (set(), set()))

    def test_identity_checks_order_and_append(self):
        with sqlite3.connect(":memory:") as db, patch.object(trial, "BATCH", 2):
            db.execute("CREATE TABLE docs(id INTEGER PRIMARY KEY, url TEXT, digest BLOB)")
            pairs = [(f"https://example.test/{i}", f"{i:064x}") for i in range(3)]
            db.executemany("INSERT INTO docs(url,digest) VALUES(?,?)",
                           [(u, bytes.fromhex(d)) for u, d in pairs])
            trial.check_rows(db, 1, pairs[1:])
            with self.assertRaises(RuntimeError):
                trial.check_rows(db, 1, pairs[1:][::-1])
            self.assertNotEqual(trial.identity(pairs), trial.identity(pairs[::-1]))
            self.assertEqual(trial.Lookup(db).get(2), pairs[1])

    def test_probe_tampering(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            words = json.dumps([str(i) for i in range(80)]).encode()
            (root / "pool-1.json").write_bytes(words)
            report = dict(expanded_sha256="hash", objects=[
                dict(indexed=1, pool_sha256=trial.sha256(words).hexdigest())])
            self.assertEqual(len(trial.questions(root, report)), 64)
            (root / "pool-1.json").write_bytes(words + b" ")
            with self.assertRaises(RuntimeError):
                trial.questions(root, report)

    def test_resume_rejects_unpaired_data(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "full").mkdir()
            with self.assertRaises(RuntimeError):
                trial.resume(root, {"objects": []}, set(), set(), None)


if __name__ == "__main__":
    main()
