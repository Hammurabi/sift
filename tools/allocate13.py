#!/usr/bin/env python3
"""Allocate a fixed measured byte budget among alternative encodings (N16).

python3 -I tools/allocate13.py --training train.jsonl --holdout test.jsonl \
    --budget 500000 --overhead 1200 --weights 1,1,1,1 --output plan.json

Each JSONL row is one (independent storage unit, variant, query) observation.
{"unit":"s2","choice":"extra-postings","q":"new york","family":"geo-ny",
 "bytes":4120,"loss":{"omissions":1,"precision":0,"passages":0,"display":0}}

Use the same frozen inputs and full alternative encodings in both splits.
Record each candidate's *total* serialized bytes including its own indexes,
pointers and metadata. Charge shared costs once via --overhead. One candidate
per unit is selected. If two changes interact, measure the combined variant.
Measure nonnegative additive losses against a frozen reference, attributing a
failure once. Each query within a unit must have all candidates, including
zero-loss observations. Use disjoint queries across splits. Optional family
IDs must be supplied consistently when used. Loss and weights allow up to six
fractional digits. The four weights are in the order shown above.

The optimizer only sees training losses. The holdout report sums independent
query-unit losses, which need not equal end-to-end reranked retrieval metrics.
Validate the materialized plan against the full corpus before deploying it.
"""
import argparse
from collections import defaultdict
from dataclasses import dataclass
from decimal import Decimal
from fractions import Fraction
import itertools
import json
from pathlib import Path
import random
import tempfile
import unicodedata


KINDS = ("omissions", "precision", "passages", "display")
SCALE = 1_000_000


def fixed(x):
    if type(x) not in (int, Decimal) or not 0 <= x <= 10**12:
        raise ValueError("expected finite nonnegative loss or weight <= 10^12")
    # Reject extreme exponents before building an unbounded denominator.
    if x and isinstance(x, Decimal) and x.adjusted() < -6:
        raise ValueError("loss or weight needs more than six fractional digits")
    n, d = x.as_integer_ratio()
    result, rem = divmod(n * SCALE, d)
    if rem:
        raise ValueError("loss or weight needs more than six fractional digits")
    return result


def normalized(raw):
    if type(raw) is not str or not raw.strip():
        raise ValueError("expected nonempty text")
    return " ".join(unicodedata.normalize("NFKC", raw).casefold().split())


def unique(pairs):
    row = dict(pairs)
    if len(row) != len(pairs):
        raise ValueError("duplicate JSON key")
    return row


@dataclass
class Panel:
    costs: dict
    losses: dict
    queries: set
    families: set
    samples: int


def read(path):
    costs, loss = {}, {}
    slots, masks, families = defaultdict(dict), {}, {}
    with path.open(encoding="utf-8-sig") as file:
        for i, line in enumerate(file, 1):
            if not line.strip():
                continue
            try:
                row = json.loads(line, parse_float=Decimal, object_pairs_hook=unique)
                unit, choice, size = row["unit"], row["choice"], row["bytes"]
                if any(type(x) is not str or not x.strip() or x != x.strip()
                       for x in (unit, choice)):
                    raise ValueError("invalid unit or choice")
                q = normalized(row["q"])
                family = normalized(row["family"]) if "family" in row else None
                if families.setdefault(q, family) != family:
                    raise ValueError("query has inconsistent family")
                key = unit, choice
                if type(size) is not int or size < 0 or costs.setdefault(key, size) != size:
                    raise ValueError("invalid or inconsistent measured bytes")
                if not isinstance(row["loss"], dict) or set(row["loss"]) != set(KINDS):
                    raise ValueError("expected losses for all four causes")
                bit = 1 << slots[unit].setdefault(choice, len(slots[unit]))
                mask = masks.get((unit, q), 0)
                if mask & bit:
                    raise ValueError("duplicate normalized query for candidate")
                masks[unit, q] = mask | bit
                values = loss.setdefault(key, [0]*4)
                for j, k in enumerate(KINDS):
                    values[j] += fixed(row["loss"][k])
            except (KeyError, ValueError, TypeError, ArithmeticError) as err:
                raise ValueError(f"{path}:{i}: {err}") from err
    if not costs:
        raise ValueError(f"{path}: empty panel")
    if any(mask.bit_count() != len(slots[unit]) for (unit, _), mask in masks.items()):
        raise ValueError(f"{path}: incomplete candidate panel")
    groups = set(families.values())
    if None in groups and len(groups) > 1:
        raise ValueError("family labels must cover every query or none")
    return Panel(costs, loss, set(families), groups - {None}, len(masks))


def weighted(values, weights):
    return sum(a*b for a, b in zip(values, weights))


def frontiers(panel, weights):
    """Prune dominated choices. Equal loss favors fewer bytes then stable IDs."""
    rows = defaultdict(list)
    for (unit, choice), size in panel.costs.items():
        score = weighted(panel.losses[unit, choice], weights)
        rows[unit].append((size, score, choice))
    groups = {}
    for unit in sorted(rows):
        options = []
        for point in sorted(rows[unit]):
            if not options or point[1] < options[-1][1]:
                options.append(point)
        groups[unit] = options
    return groups


def quota(groups, slack):
    """Uniform control. Split discretionary bytes equally after each minimum."""
    extra = slack // len(groups)
    return {u:next(p for p in reversed(rows) if p[0] <= rows[0][0]+extra)
            for u, rows in groups.items()}


def totals(plan):
    return sum(p[0] for p in plan.values()), sum(p[1] for p in plan.values())


def slope(a, b):
    return Fraction(a[1]-b[1], b[0]-a[0])


def relaxed(groups, slack):
    """Fractional convex-envelope relaxation with an integral repair."""
    plan, edges = {}, []
    for u, points in groups.items():
        hull = []
        for point in points:
            while len(hull) >= 2 and slope(hull[-2], hull[-1]) <= slope(hull[-1], point):
                hull.pop()
            hull.append(point)
        plan[u] = points[0]
        for a, b in zip(hull, hull[1:]):
            edges.append((-slope(a, b), u, b))
    edges.sort()
    fractional_gain = Fraction(0)
    for neg_rate, u, b in edges:
        cost = b[0]-plan[u][0]
        if cost > slack:
            fractional_gain = -neg_rate * slack
            break
        plan[u] = b
        slack -= cost
    # A fractional choice understates the best integral loss. Round the bound
    # up to an integer in the exact fixed-point objective.
    lower = totals(plan)[1] - int(fractional_gain)
    if slack and fractional_gain:
        # Fill stranded bytes with whole upgrades, including points skipped
        # on convexification. Take at most one extra upgrade per unit.
        upgrades = sorted((-slope(plan[u], p), u, p)
                          for u, rows in groups.items() for p in rows
                          if 0 < p[0]-plan[u][0] <= slack)
        used = set()
        for _, u, p in upgrades:
            if u not in used and p[0]-plan[u][0] <= slack:
                slack -= p[0]-plan[u][0]
                plan[u] = p
                used.add(u)
    return plan, lower


def exact(groups, slack, limit):
    """Sparse multiple-choice knapsack, bounded by total candidate transitions."""
    states = [(0, 0, None)]
    picks = {}
    for u, rows in groups.items():
        if len(rows) == 1:
            picks[u] = rows[0]
            continue
        limit -= len(rows)*len(states)
        if limit < 0:
            return None
        best = {}
        for used, loss, tail in states:
            for p in rows:
                cost = used + p[0]-rows[0][0]
                if cost > slack:
                    break
                score = loss + p[1]
                if cost not in best or score < best[cost][0]:
                    best[cost] = score, (u, p, tail)
        states = []
        for cost in sorted(best):
            score, path = best[cost]
            if not states or score < states[-1][1]:
                states.append((cost, score, path))
    tail = states[-1][2]
    while tail is not None:
        u, picks[u], tail = tail
    return picks


def solve(groups, slack, limit):
    plan, lower = relaxed(groups, slack)
    uniform = quota(groups, slack)
    plan = min((plan, uniform), key=lambda p: totals(p)[::-1])
    if totals(plan)[1] == lower:
        return plan, "tight fractional bound", lower
    optimum = exact(groups, slack, limit)
    if optimum is not None:
        return optimum, "exact sparse knapsack", totals(optimum)[1]
    return plan, "bounded approximation", lower


def metrics(panel, plan, weights):
    totals_by_kind = [0]*4
    for u, (_, _, choice) in plan.items():
        for i, loss in enumerate(panel.losses[u, choice]):
            totals_by_kind[i] += loss
    score = weighted(totals_by_kind, weights)
    return {"by_cause": {k:v/SCALE for k, v in zip(KINDS, totals_by_kind)},
            "weighted_loss": score/SCALE**2,
            "weighted_loss_per_query_unit": score/(SCALE**2*panel.samples)}


def run(train, holdout, budget, overhead, weights, limit):
    if train.costs != holdout.costs:
        raise ValueError("train/holdout choices or measured bytes disagree")
    if (train.queries & holdout.queries or train.families & holdout.families
            or bool(train.families) != bool(holdout.families)):
        raise ValueError("queries and families must be disjoint with consistent labeling")
    if len(weights) != 4 or min(weights) < 0 or not any(weights):
        raise ValueError("need four nonnegative weights, at least one positive")
    if min(budget, overhead, limit) < 0:
        raise ValueError("negative budget, overhead or transition limit")
    groups = frontiers(train, weights)
    minimum = overhead + sum(v[0][0] for v in groups.values())
    slack = budget-minimum
    if slack < 0:
        raise ValueError(f"minimum measured storage is {minimum} bytes")
    winner, method, lower = solve(groups, slack, limit)
    equal = (SCALE,)*4
    controls = {"selected": (winner, method),
                "uniform": (quota(groups, slack), "equal extra allowance")}
    if weights != equal:
        controls["unweighted"] = solve(frontiers(train, equal), slack, limit)[:2]
    else:
        controls["unweighted"] = winner, method
    controls["lexical"] = solve(frontiers(train, (SCALE,SCALE,0,0)), slack, limit)[:2]
    reports = {}
    for name, (plan, algorithm) in controls.items():
        size = overhead+totals(plan)[0]
        if size > budget or len(plan) != len(groups):
            raise RuntimeError("allocation invariant failed")
        reports[name] = dict(method=algorithm, bytes=size, slack=budget-size,
                             choices={u:p[2] for u, p in sorted(plan.items())},
                             training=metrics(train, plan, weights),
                             holdout=metrics(holdout, plan, weights))
    return dict(format="sift-allocation-v1", budget=budget, overhead=overhead,
                minimum_bytes=minimum, units=len(groups),
                training_query_units=train.samples, holdout_query_units=holdout.samples,
                weights={k:v/SCALE for k, v in zip(KINDS, weights)},
                selected_training_loss_lower_bound=lower/SCALE**2,
                selected_training_loss_gap_bound=(totals(winner)[1]-lower)/SCALE**2,
                plans=reports)


def self_test():
    rng = random.Random(331)
    for _ in range(160):
        count = rng.randint(1,5)
        costs, losses = {}, {}
        for u in range(count):
            for k in range(4):
                costs[u, k] = rng.randrange(26)
                losses[u, k] = [rng.randrange(30) for _ in KINDS]
        weights = (1, 2, 4, 8)
        groups = frontiers(Panel(costs, losses, set(), set(), 0), weights)
        slack = rng.randrange(40)
        cap = sum(v[0][0] for v in groups.values()) + slack
        optimum = min(sum(weighted(losses[u,k],weights) for u, k in enumerate(p))
                      for p in itertools.product(range(4), repeat=count)
                      if sum(costs[u,k] for u,k in enumerate(p)) <= cap)
        for limit in (0, 100000):
            plan, _, bound = solve(groups, slack, limit)
            size, loss = totals(plan)
            assert size <= cap and bound <= optimum <= loss
            assert not limit or loss == optimum
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp)/"scores.jsonl"

        def build(q, family, choices=(0,1,2), flip=False, size=1):
            rows = []
            for choice in choices:
                vals = [(4,0,1,0), (0,0,1,0), (4,0,0,0)][choice]
                if flip:
                    vals = vals[::-1]
                rows.append(dict(q=q, family=family, unit="unit", choice=str(choice),
                                 bytes=size+int(choice>0), loss=dict(zip(KINDS, vals))))
            path.write_text("".join(json.dumps(row)+"\n" for row in rows),encoding="utf-8")
            return read(path)

        train = build("solar", "astronomy")
        test = build("astronaut", "human")

        def check(data, budget=3):
            return run(train, data, budget, 1, (SCALE,SCALE,6*SCALE,SCALE), 500)

        result = check(test)
        assert result["plans"]["selected"]["choices"]["unit"] == "2"
        assert result["plans"]["unweighted"]["choices"]["unit"] == "1"
        assert check(build("other","books",flip=True))["plans"]["selected"]["choices"] == {"unit":"2"}
        for fail in (lambda:check(build(" SOLAR ", "x")), lambda:check(build("other","Astronomy")),
                     lambda:check(build("q","q",size=2)), lambda:check(test,1),
                     lambda:build("x","y",(0,0)), lambda:check(build("x","y",(0,1)))):
            try:
                fail()
            except ValueError:
                continue
            raise AssertionError("incorrectly accepted bad input")
    print("160 brute-force comparisons, bound checks, allocation and split checks passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__,formatter_class=argparse.RawDescriptionHelpFormatter)
    for flag in ("training","holdout","output"):
        parser.add_argument("--"+flag, type=Path)
    parser.add_argument("--budget", type=int)
    parser.add_argument("--overhead", type=int, default=0)
    parser.add_argument("--weights", default="1,1,1,1", help="omissions,precision,passages,display")
    parser.add_argument("--max-transitions", type=int, default=250000)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.budget is None or not args.training or not args.holdout:
        parser.error("--training, --holdout and --budget are required")
    try:
        weights = tuple(fixed(Decimal(v)) for v in args.weights.split(","))
        report = run(read(args.training), read(args.holdout), args.budget,
                     args.overhead, weights, args.max_transitions)
        output = json.dumps(report, indent=2, sort_keys=True, allow_nan=False)
        if args.output:
            with args.output.open("x", encoding="utf-8") as file:
                print(output, file=file)
        else:
            print(output)
    except (ValueError, ArithmeticError, OSError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
