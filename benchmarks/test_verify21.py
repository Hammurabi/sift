"""Regression cases for rejecting incomplete, mixed and miscounted evidence."""
from pathlib import Path
import sys
import unittest
sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify21 as audit


class Evidence(unittest.TestCase):
    def setUp(self):
        self.frozen = audit.read("snapshot")
        self.small = audit.read("global-100k")

    def check_small(self):
        return audit.global_checks(self.small, 100000, self.frozen)

    def test_population(self):
        self.check_small()
        self.small["objects"].pop()
        with self.assertRaises(ValueError):
            self.check_small()

    def test_changed_binary(self):
        self.small["versions"]["current"] = self.small["versions"]["full"]
        with self.assertRaises(ValueError):
            self.check_small()

    def test_omitted_peak(self):
        self.small["objects"][0]["peak_bytes"] -= 1
        with self.assertRaises(ValueError):
            self.check_small()

    def test_missing_probe(self):
        self.small["audit"]["phrases"]["agreement"]["queries"] -= 1
        with self.assertRaises(ValueError):
            self.check_small()

    def test_median(self):
        audit.check_timing(self.frozen)
        self.frozen["web"]["tests"]["extended"]["medians"]["current"]["p99_us"] -= 1
        with self.assertRaises(ValueError):
            audit.check_timing(self.frozen)

    def test_cost(self):
        self.frozen["comparison"]["initial_publish_s"]["current"] -= 1
        with self.assertRaises(ValueError):
            audit.check_timing(self.frozen)


if __name__ == "__main__":
    unittest.main()
