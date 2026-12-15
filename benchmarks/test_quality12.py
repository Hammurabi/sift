"""Offline properties of the held-out split, metrics, and replay checks."""
from collections import Counter
from itertools import islice, product
import json
from math import log2
from pathlib import Path
import random
import runpy
import unittest
from unittest.mock import patch

bench = runpy.run_path(str(Path(__file__).with_name("quality12.py")))
normalize = runpy.run_path(str(Path(__file__).resolve().parents[1]/"tools"/"distill.py"))["normalize"]


class Quality(unittest.TestCase):
    def test_disjoint_queries_and_sources(self):
        rng = random.Random(811)
        terms = ["term"+"".join(key) for key in islice(product("abcdefghijklmnopqrstuvwxyz", repeat=4), 60000)]
        docs = [" ".join([str(500+i), *rng.choices(terms, k=38)]) for i in range(18000)]
        lessons, probes = bench["probes"](docs[:2000], docs[2000:])
        self.assertEqual(Counter(k for k, _, _ in probes), {k:2000 for k in bench["KINDS"]})
        self.assertEqual(len({i for _, _, (i,) in probes}), 10000)
        seen = set(map(normalize, lessons))
        self.assertEqual(len(seen), 512)
        for kind, q, (i,) in probes:
            body = docs[1999+i]
            key = normalize(q)
            self.assertEqual(key, bench["identity"](q))
            self.assertNotIn(key, seen)
            self.assertTrue(set(key).issubset(body.split()))
            if kind == "phrase":
                self.assertIn(q[1:-1], body)
            seen.add(key)

    def test_order_and_source_are_separate(self):
        q = [("single","item",(1,)), ("numeric","12 sample",(5,)),
             ("arabic","عبارة",(2,))]
        ref = [[1,2], [5], [2]]
        scored = bench["score"](q, [[2,1], [], [2]], ref)
        self.assertEqual(scored["web"]["overlap10"], round(2/3,6))
        self.assertEqual(scored["web"]["ordered10"], 0)
        self.assertEqual(scored["web"]["recall10"], .5)
        self.assertEqual(scored["web"]["mrr10"], .25)
        self.assertAlmostEqual(scored["web"]["ndcg10"], .5/log2(3), places=6)
        self.assertEqual(scored["arabic"]["recall10"], 1)

    def test_recall_boundaries(self):
        self.assertEqual(bench["quality"](list(range(1,101)),(10,100))[:3], (.5,1,.1))
        self.assertEqual(bench["quality"]([], (3,)), (0,0,0,0))

    def test_replay_and_evidence(self):
        def fake(raw):
            request = json.loads(raw)
            self.assertTrue(request["lexical"])
            if request.get("evidence_only"):
                self.assertEqual(request["limit"], 10)
                return []
            return ["https://catalog.example/source1"]
        q = [("single","item",(1,))]
        clock = iter([0, .01, .02, .025])
        with patch.dict(bench["measure"].__globals__, monotonic=lambda: next(clock)):
            ids, timings = bench["measure"](fake, q, 1)
        self.assertEqual(ids, [[1]])
        self.assertEqual(timings["initial"]["qps"], 100)
        self.assertEqual(timings["replay"]["qps"], 200)
        self.assertEqual(timings["strict_source_hits"], 0)
        changed = iter([fake(b'{"lexical":true}'), []])
        with self.assertRaisesRegex(ValueError, "changed ordering"):
            bench["measure"](lambda _: next(changed), q, 1)


if __name__ == "__main__":
    unittest.main()
