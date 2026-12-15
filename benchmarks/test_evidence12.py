"""Offline corruption and coverage checks for the published SIFT 0.12 data."""
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from xml.etree import ElementTree

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import evidence12


class Evidence(unittest.TestCase):
    def setUp(self):
        self.data = json.loads((HERE.parent/"docs"/"evidence-0.12.json").read_bytes())

    def test_published_bundle_and_chart(self):
        evidence12.validate(self.data)
        chart = evidence12.chart(self.data)
        self.assertEqual(ElementTree.fromstring(chart).tag, "{http://www.w3.org/2000/svg}svg")
        self.assertEqual(chart, (HERE.parent/"docs"/"coverage12.svg").read_text(encoding="utf8"))

    def test_mismatched_results(self):
        d = self.data
        tests = [
            (d["wet"]["runs"]["0.12-impact"], "docs_sha256", "different"),
            (d["sweep"]["meta"], "archive", "other"),
            (d["budgets"]["runs"]["excerpt-256"], "results_sha256", "different"),
            (d["quality"]["runs"]["distilled"], "model_bytes", 0),
            (d["cross"]["runs"]["ar-en"]["metrics"]["packed"], "recall10", 1.1),
            (d["vectors"]["packed512"], "database_bytes", 64),
            (d["parity"]["readers"]["exact"], "differences", 1),
            (d["hybrid"], "vectors", 0),
            (d["hybrid"]["hybrid_vs_full"], "common_hits", 101),
        ]
        for obj, field, value in tests:
            with self.subTest(field=field), patch.dict(obj, {field: value}):
                with self.assertRaises(ValueError):
                    evidence12.validate(d)
        del d["wet"]["runs"]["0.12-direct"]
        with self.assertRaises(ValueError):
            evidence12.validate(d)


if __name__ == "__main__":
    unittest.main()
