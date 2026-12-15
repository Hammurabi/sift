"""Offline unit tests. No network or benchmark reports are created."""
import gzip
from io import BytesIO
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import unseen20 as u


class Response(BytesIO):
    status = 200
    length = 0


class Holdout(unittest.TestCase):
    def test_truncated_archive_retry_starts_over(self):
        raw = b"example" * 200_000
        compressed = gzip.compress(raw)
        with patch.object(u.http.client, "HTTPSConnection") as conn, patch.object(u.time, "sleep"):
            conn.return_value.getresponse.side_effect = [
                Response(compressed[:-2]), Response(compressed)]
            stream = BytesIO()
            self.assertEqual(u.download(u.MANIFEST, stream), u.sha256(raw).hexdigest())
            self.assertEqual(stream.read(), raw)
            self.assertEqual(conn.return_value.request.call_count, 2)

    def test_original_records_and_boundaries(self):
        buf = b"WARC/1.0\r\nWARC-Type: conversion\r\nContent-Length: 3\r\n\r\none\r\n\r\n"
        source = b"WARC/1.0\r\nWARC-Type: warcinfo\r\nContent-Length: 1\r\n\r\nx\r\n\r\n"
        self.assertEqual([h + b + b"\r\n\r\n" for h, b in u.records(BytesIO(source + buf * 2))],
                         [buf, buf])
        with self.assertRaises(RuntimeError):
            list(u.records(BytesIO(buf[:-1])))

    def test_shard_carry_and_unavailable_object(self):
        candidates = [u.OBJECT.replace("00739.", f"{i:05d}.") for i in range(7)]
        manifest = ("\n".join([u.OBJECT, *candidates, "../../bad", candidates[0]]) + "\n").encode()
        order = u.paths(BytesIO(manifest))
        self.assertEqual(set(order), set(candidates))

        def download(path, target):
            if path == u.MANIFEST:
                target.write(manifest)
                target.seek(0)
            elif path == order[0]:
                raise FileNotFoundError()
            return "test"

        def select(_, __, ___, urls, bodies, stats):
            for i in range(21_000):
                n = len(urls)
                pair = (str(n), f"hash{n}")
                urls.add(pair[0])
                bodies.add(pair[1])
                yield b"x", pair

        pinned = {i: (str(i), f"hash{i}") for i in range(20_955)}
        result = {"objects": []}
        with tempfile.TemporaryDirectory() as work, patch.object(u, "download", download), \
                patch.object(u, "select", select):
            root = Path(work)
            folds = u.prepare(root, None, pinned, result, lambda: None)
            self.assertEqual(result["selected"], 100_000)
            self.assertEqual(len(folds), 5)
            self.assertEqual(folds[1][0][0], "40955")
            self.assertTrue(all((root / f"{i}.wet").stat().st_size == 20_000 for i in range(5)))
            self.assertTrue(result["objects"][0]["unavailable"])

    def test_incomplete_cannot_merge(self):
        with self.assertRaises(RuntimeError):
            u.summarize({"selected": 100_000, "shards": [{"documents": 20_000}] * 4})


if __name__ == "__main__":
    unittest.main()
