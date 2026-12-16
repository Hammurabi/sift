"""Validate release checks against small corruptions of the saved 0.22a inputs."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify22 as v


class Audit(unittest.TestCase):
    def setUp(self):
        self.row = v.read("snapshot")
        self.base = v.read("snapshot", "0.21a")["web"]

    def audit(self):
        return v.audit(self.row, self.base, 20955)

    def test_identity(self):
        self.row["expanded_sha256"] = "0"*64
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()

    def test_phrases(self):
        self.assertEqual(self.audit()["phrases"]["common_hits"], 28)
        self.row["audit"]["phrases"]["query_sha256"] = "1"*64
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()

    def test_order(self):
        self.row["long_phrases"]["words_12"]["current"]["ordered_sha256"] = "0"*64
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()

    def test_storage(self):
        self.row["peak_bytes_per_page"] = self.row["published_bytes_per_page"]
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()

    def test_disk(self):
        self.row["sizes"]["current"]["reader"]["disk"] = False
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()

    def test_evidence(self):
        self.row["audit"]["strict"]["current"]["partial"] = [5]
        with self.assertRaises((ValueError, AssertionError, RuntimeError)):
            self.audit()


if __name__ == "__main__":
    unittest.main()
