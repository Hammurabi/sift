"""Small deterministic tests for the publication overlap audit."""
from unittest import TestCase, main
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from peaks19 import audit_peaks


class PeakTests(TestCase):
    def setUp(self):
        def sample():
            return dict(samples=2, sampled_peak_bytes=1000)
        def publication():
            return dict(report={})
        self.web = dict(
            documents=3, workspace={name:sample() for name in
                ("initial_import", "packing", "first_publication", "recrawl_and_removal")},
            builds={"current": publication()},
            updates={"current": {key: publication() for key in ("idle", "edit", "remove")}},
            swap=dict(report=dict(compacted_buckets=1), monitor=sample(),
                      before=dict(rows=2, snapshot_bytes=980),
                      settled=dict(rows=2, files=1, snapshot_bytes=990),
                      snapshot_overlap_lower_bound=1970),
        )

    def test_strict_limit(self):
        self.assertTrue(all(audit_peaks(self.web)["checks"].values()))
        self.web["workspace"]["initial_import"]["sampled_peak_bytes"] = 3000
        self.assertFalse(audit_peaks(self.web)["checks"]["sampled_bootstrap_below_1000"])

    def test_switch_floor_overrides_missed_sample(self):
        swap = self.web["swap"]
        swap["before"]["snapshot_bytes"] += 30
        swap["snapshot_overlap_lower_bound"] += 30
        audit = audit_peaks(self.web)
        self.assertEqual(audit["stages"]["swap"]["bytes"], 2000)
        self.assertFalse(audit["checks"]["swap_below_1000_including_overlap"])

    def test_writer_catches_wal_growth(self):
        self.web["updates"]["current"]["edit"]["report"]["publication_peak_bytes"] = 2010
        self.web["swap"]["report"]["publication_peak_bytes"] = 2100
        audit = audit_peaks(self.web)
        self.assertEqual(audit["stages"]["swap"]["bytes"], 2100)
        self.assertFalse(audit["checks"]["sampled_updates_below_1000"])

    def test_rolling_counts_only_shared_paths_once(self):
        swap = self.web["swap"]
        swap.update(shared_bytes=700, shared_files=2, snapshot_overlap_lower_bound=1270)
        swap["report"].update(rolling=True, max_snapshot_overlap_bytes=1270)
        swap["settled"]["files"] = 3
        self.assertEqual(audit_peaks(self.web)["stages"]["swap"]["bytes"], 1270)
        swap["shared_bytes"] += 1
        with self.assertRaises(ValueError):
            audit_peaks(self.web)

    def test_fail_incomplete_rebuild(self):
        self.web["swap"]["report"]["compacted_buckets"] = 2
        with self.assertRaises(ValueError):
            audit_peaks(self.web)


if __name__ == "__main__":
    main()
