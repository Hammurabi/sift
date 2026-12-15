"""Offline regression tests. Run python3 -I benchmarks/suite/test_suite.py."""
from contextlib import closing, redirect_stderr, redirect_stdout
import gzip
import hashlib
import io
import itertools
import json
import math
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import corpus
import run
import sqlite


def wet(url, text, language="eng"):
    payload = text.encode()
    header = (
        "WARC/1.1\r\nWARC-Type: conversion\r\n"
        f"WARC-Target-URI: https://example.org/{url}\r\n"
        f"WARC-Identified-Content-Language: {language}\r\n"
        f"Content-Length: {len(payload)}\r\n\r\n"
    )
    return header.encode() + payload + b"\r\n\r\n"


class CorpusTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.object(corpus.urllib.request, "urlopen",
                                       side_effect=AssertionError("unexpected network request")))

    def test_normalization_query_limits_and_whole_word_byte_cap(self):
        self.assertEqual(corpus.normalize("CAFE\u0301_ماء—42!"), ["café", "ماء", "42"])
        self.assertEqual(corpus.keywords("OR 123 A moon MOON tide " + "x" * 40), ["moon", "tide"])
        self.assertEqual(corpus.keywords("one two three four five six seven eight nine"),
                         "one two three four five six seven eight".split())
        prefix = "é" * 767 + " x"
        self.assertEqual(len(prefix.encode()), 1536)
        self.assertEqual(corpus.passage(prefix + " moon"), prefix)
        self.assertEqual(corpus.passage("é" * 767 + " ماء"), "é" * 767)
        fixture = corpus.Fixture(io.BytesIO())
        for body in ("", prefix + "x"):
            with self.assertRaises(ValueError):
                fixture.emit(body)
        self.assertEqual(fixture.count, 0)

    def test_wet_member_boundaries_filtering_and_partial_download_replay(self):
        first = wet("one#fragment", "café\r\n\r\nWARC/1.0\r\nembedded", "eng,fra")
        second = wet("two", "second", "en")
        skipped = wet("skip", "ignored", "fra,eng")
        # The first transfer ends inside the second record. A retry must
        # skip exactly one accepted record, even with an ignored member.
        transfers = [io.BytesIO(gzip.compress(first + skipped + second[:-5])),
                     io.BytesIO(b"".join(map(gzip.compress, [first, skipped, second])))]
        with patch.object(corpus, "download", side_effect=transfers), patch.object(corpus.time, "sleep"):
            rows = list(corpus.web_rows("offline.wet.gz"))
        self.assertEqual(rows, [(b"https://example.org/one", "café\r\n\r\nWARC/1.0\r\nembedded"),
                                (b"https://example.org/two", "second")])
        self.assertTrue(all(stream.closed for stream in transfers))

    def test_wet_rejects_invalid_framing_and_lengths(self):
        for data in [b"invalid\r\n", b"WARC/1.0\r\nContent-Length: -1\r\n\r\n",
                     b"WARC/1.0\r\nContent-Length: 67108865\r\n\r\n",
                     b"WARC/1.0\r\nContent-Length: 0\r\ncontent-length: 1\r\n\r\n"]:
            with self.subTest(data=data), self.assertRaises(ValueError):
                list(corpus.wet_records(io.BytesIO(data)))
        for data in [b"WARC/1.0\r\n", wet("cut", "short")[:-6], wet("cut", "short")[:-1]]:
            with self.subTest(data=data), self.assertRaises(EOFError):
                list(corpus.wet_records(io.BytesIO(data)))

    def test_generated_web_fixture_deduplicates_and_checks_both_hashes(self):
        text = "solar wind storage pressure data " * 10
        first = "coast " + text
        second = "inland " + text
        source = b"".join([wet("short", "too short"), wet("a#x", first), wet("a#y", second),
                           wet("duplicate", first.upper()), wet("b", second)])
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        folder = root / "fixture"
        with patch.object(corpus, "download", return_value=io.BytesIO(gzip.compress(source))), \
                patch.object(sys, "argv", ["corpus.py", "web", str(folder), "--limit", "2"]), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            corpus.main()
        self.assertEqual({p.name for p in folder.iterdir()}, {"docs.tsv", "meta.json", "queries.json"})
        docs, queries = folder / "docs.tsv", folder / "queries.json"
        meta = json.loads((folder / "meta.json").read_bytes())
        fields, raw = run.inspect_source(docs, 2)
        self.assertEqual([fields[i][2] for i in (1, 2)], [first.strip(), second.strip()])
        self.assertEqual(raw["tokens"], 102)
        self.assertEqual(raw["term_doc_pairs"], 12)
        self.assertEqual(raw["docs_sha256"], meta["docs_sha256"])
        self.assertEqual(raw["body_bytes"], meta["body_bytes"])
        self.assertEqual(hashlib.sha256(queries.read_bytes()).hexdigest(), meta["queries_sha256"])
        self.assertEqual({tuple(q["words"]) for q in json.loads(queries.read_bytes())},
                         {("coast",), ("inland", "solar")})
        # Exercise preflight only. These tests never change CPU affinity.
        with patch.object(run.os, "sched_getaffinity", return_value={0}, create=True), \
                patch.object(run.os, "sched_setaffinity", create=True):
            for path, message in [(queries, "query hash"), (docs, "document hash")]:
                original = path.read_bytes()
                path.write_bytes(original.replace(b"coast", b"beach"))
                with self.assertRaisesRegex(ValueError, message):
                    run.bench("sqlite", folder, root)
                path.write_bytes(original)
        self.assertFalse((root / "data").exists())

    def test_scifact_projects_only_positive_labels_onto_retained_ids(self):
        files = {
            "corpus.jsonl": b'{"_id":10,"title":"Ocean","text":"tides"}\n'
                             b'{"_id":11,"title":"OCEAN","text":"tides!"}\n'
                             b'{"_id":12,"title":"Coastal","text":"winds"}\n',
            "queries.jsonl": b'{"_id":1,"text":"What are TIDES?"}\n{"_id":2,"text":"wind"}\n',
            "qrels/test.tsv": b"query\tcorpus\tscore\n1\t11\t1\n1\t12\t0\n2\t999\t1\n",
        }
        out = corpus.Fixture(io.BytesIO())
        with patch.object(corpus, "science_files", return_value=(files, {})):
            corpus.scifact(out, 2)
        self.assertEqual(out.count, 2)
        self.assertEqual(out.queries, [{"words": ["tides"], "relevant": {"1": 1}}])


class MeasurementTests(unittest.TestCase):
    def test_linear_gain_reciprocal_rank_and_recall_cutoffs(self):
        ndcg, rr, recall = run.metrics([9, 2, 1], {"1": 3, "2": 1, "3": 2})
        self.assertAlmostEqual(ndcg, (1 / math.log2(3) + 3 / 2) / (3 + 2 / math.log2(3) + 1 / 2))
        self.assertEqual((rr, recall), (0.5, 2 / 3))
        ranking = list(range(1, 102))
        self.assertEqual(run.metrics(ranking, {"11": 1, "100": 1, "101": 1}), (0, 0, 2 / 3))
        self.assertEqual(run.metrics(ranking, {"10": 1}), (1 / math.log2(11), 0.1, 1))
        self.assertEqual(run.metrics([], {"1": 1}), (0, 0, 0))
        with self.assertRaises(ValueError):
            run.metrics([], {})

    def test_nearest_rank_latency_and_result_validation(self):
        self.assertEqual(run.summary(i / 1000 for i in range(100, 0, -1)),
                         dict(n=100, p50_ms=50, p95_ms=95, p99_ms=99))
        engine = Mock()
        for hits in ([1, 1], [1, 2, 3], [0], [4], [True], [1.0], ["1"]):
            engine.query.return_value = hits
            with self.subTest(hits=hits), self.assertRaises(ValueError):
                run.ask(engine, ["word"], 2, 3)
        engine.query.return_value = []
        self.assertEqual(run.ask(engine, ["absent"], 2, 3), [])

    def test_workload_separates_warm_trials_display_and_quality(self):
        engine = Mock()
        engine.query.side_effect = lambda words, k: [] if words == ["miss"] else [2, 1]
        questions = [{"words": ["match"], "relevant": {"2": 1}},
                     {"words": ["miss"], "relevant": {"3": 1}}]
        with patch.object(run, "monotonic", side_effect=itertools.count()):
            report = run.workload(engine, questions, 3, 3)
            self.assertEqual(report["quality"], dict(ndcg10=0.5, mrr10=0.5, recall100=0.5))
            self.assertEqual(report["warm"]["n"], 6)
            self.assertEqual(report["warm"]["hits"], 2)
            self.assertEqual(report["warm"]["nonempty"], 1)
            self.assertEqual(report["warm"]["runs"], [0.4] * 3)
            self.assertEqual(engine.query.call_count, 12)
            self.assertEqual(engine.query.call_args_list[-2:], [call(["match"], 100), call(["miss"], 100)])
            engine.get.assert_called_once_with(2)
            del questions[0]["relevant"]
            with self.assertRaisesRegex(ValueError, "partial judgments"):
                run.workload(engine, questions, 3, 1)
            del questions[1]["relevant"]
            self.assertIsNone(run.workload(engine, questions, 3, 1)["quality"])

    def test_fixture_and_display_integrity(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory())) / "bad.tsv"
        for row in (b"0\tu\tt\tbody\n", b"1\tu\tt\t\n", b"1\tu\tt\n", b""):
            path.write_bytes(row)
            with self.subTest(row=row), self.assertRaises(ValueError):
                run.inspect_source(path, 1)
        source = {1: ("url", "title", "one two three")}
        engine = Mock()
        engine.get.return_value = ("url", "title", "two")
        self.assertEqual(run.verify_fields(engine, source, True), {"tested": 1, "exact": 0})
        with self.assertRaises(ValueError):
            run.verify_fields(engine, source, False)
        for fields in [("bad", "title", "two"), ("url", "bad", "two"),
                       ("url", "title", "one three"), ("url", "title", "")]:
            engine.get.return_value = fields
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                run.verify_fields(engine, source, True)

    def test_pisa_display_charges_compressed_sidecar_only_to_total(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        source = root / "docs.tsv"
        with source.open("wb") as stream:
            corpus.Fixture(stream).emit("ماء café")
        index = Mock()
        index.storage.return_value = {"total_bytes": 1234, "index_bytes": 1234}
        with closing(run.PISADisplay(index, root)) as engine:
            engine.build(source)
            engine.cold_restart()
            self.assertEqual(engine.get(1), ("https://bench.example/1", "record", "ماء café"))
            sizes = engine.storage()
            self.assertGreater(sizes["fields_bytes"], 0)
            self.assertEqual(sizes["total_bytes"], 1234 + sizes["fields_bytes"])
            self.assertEqual(sizes["index_bytes"], 1234)
        index.close.assert_called_once_with()

    def test_sqlite_round_trip_or_query_append_and_restart(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        source = root / "docs.tsv"
        home = root / "db"
        home.mkdir()
        with source.open("wb") as stream:
            out = corpus.Fixture(stream)
            for text in ["sun ماء", "wind power", "sun wind", "ocean"]:
                out.emit(text)
        checks, _ = run.inspect_source(source, 4)
        with closing(sqlite.Engine(home, 0)) as engine:
            try:
                engine.build(source)
            except sqlite3.OperationalError as exc:
                if "no such module: fts5" in str(exc):
                    self.skipTest("Python SQLite lacks FTS5")
                raise
            engine.cold_restart()
            self.assertEqual(engine.count(), 4)
            self.assertEqual(set(run.ask(engine, ["sun", "wind"], 10, 4)), {1, 2, 3})
            self.assertEqual(engine.query(["ماء"], 10), [1])
            self.assertEqual(engine.query(["record", "bench"], 10), [])
            self.assertEqual(run.verify_fields(engine, checks, False), {"tested": 4, "exact": 4})
            source.write_bytes(b"5\thttps://bench.example/5\trecord\tgeothermal power\n")
            engine.append(source)
            self.assertEqual(engine.query(["geothermal"], 1), [5])
            engine.cold_restart()
            self.assertEqual(engine.count(), 5)
            self.assertEqual(engine.get(5)[2], "geothermal power")
            sizes = engine.storage()
            self.assertGreaterEqual(sizes["total_bytes"], sizes["main_file_bytes"])
            if sizes["index_bytes"] is not None:
                self.assertTrue(0 < sizes["index_bytes"] <= sizes["total_bytes"])
            with self.assertRaises(ValueError):
                engine.append(source)


class RecoveryTests(unittest.TestCase):
    def test_typesense_waits_for_the_full_collection(self):
        from engines_http import Container
        import typesense
        engine = object.__new__(typesense.Engine)
        with patch.object(Container, "cold_restart") as restart, \
                patch.object(typesense.time, "sleep") as sleep, redirect_stdout(io.StringIO()):
            engine.count = Mock(side_effect=[100000, 98000, 99500, 100000])
            engine.cold_restart()
            restart.assert_called_once()
            self.assertEqual(sleep.call_count, 2)
            engine.count = Mock(side_effect=[100000, 100001])
            with self.assertRaisesRegex(RuntimeError, "restored"):
                engine.cold_restart()
            engine.count = Mock(side_effect=[100000, 97000])
            with patch.object(typesense.time, "monotonic", side_effect=[0, 181]), \
                    self.assertRaisesRegex(RuntimeError, "97000"):
                engine.cold_restart()


class ReportTests(unittest.TestCase):
    def setUp(self):
        import report
        self.report = report
        self.source = Path(__file__).resolve().parents[2] / "docs" / report.RAW
        self.data = report.load(self.source)

    def test_complete_and_regenerable(self):
        self.report.validate(self.data)
        from xml.etree.ElementTree import fromstring
        for name, svg in self.report.charts(self.data["corpora"]):
            self.assertEqual((self.source.parent / name).read_text(encoding="utf8"), svg)
            self.assertEqual(fromstring(svg).tag, "{http://www.w3.org/2000/svg}svg")

    def test_rejects_mismatched_inputs_incomplete_tests_and_failed_appends(self):
        web = self.data["corpora"]["web"]["results"]
        cases = [(web["sqlite"], "queries_sha256", "different queries"),
                 (web["lucene"]["raw"], "docs_sha256", "different docs"),
                 (web["pisa"], "cpu", 12345),
                 (web["sift"], "mixed", None),
                 (web["sift"]["check"], "exact", 0),
                 (web["tokens"]["warm"], "qps", 0),
                 (web["elastic"]["storage"], "total_bytes", 99)]
        for target, field, value in cases:
            with self.subTest(field=field), patch.dict(target, {field: value}):
                with self.assertRaises(ValueError):
                    self.report.validate(self.data)
        del web["tantivy"]
        with self.assertRaises(ValueError):
            self.report.validate(self.data)

    def test_report_from_action_artifacts(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        for name, data in self.data["corpora"].items():
            folder = root / ("measurements-" + name)
            folder.mkdir()
            (folder / "meta.json").write_bytes(json.dumps(data["meta"]).encode())
            (folder / "host.txt").write_text("\n".join(data["host"]), encoding="utf8")
            for key, row in data["results"].items():
                (folder / f"{name}-{key}.json").write_bytes(json.dumps(row).encode())
            if "recovery" in data:
                (folder / "recovery.json").write_bytes(json.dumps(data["recovery"]).encode())
            if "steady" in data:
                stream = "".join(f"STEADY {json.dumps(r)}\n" for r in data["steady"].values())
                (folder / "steady.txt").write_bytes(stream.encode())
        bundle = self.report.load(root)
        self.report.validate(bundle)
        self.assertEqual(self.report.tables(bundle["corpora"]), self.report.tables(self.data["corpora"]))


if __name__ == "__main__":
    unittest.main()
