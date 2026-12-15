#!/usr/bin/env python3
"""Measure N5/N6 on an exact, body-only positional index.

    python3 -I tools/postings13.py --documents pages.jsonl --repeats 3
    python3 -I tools/postings13.py --self-test

Each JSONL object supplies text (or body). Use --documents - for stdin.
Document numbers are zero-based nonblank row ordinals. Token positions use
Python Unicode word runs and lowercase, with no stemming or stop-word list.

This is an isolated codec experiment. It does not read or emulate a SIFT or
Lucene segment. The byte counts cover the complete experimental index,
including prefix restart keys, page lengths, list pointers, block skips,
positions and page checksums. Stored bodies, titles, URLs, norms, database
overhead and query execution are outside the comparison. The compressed
variant keeps raw pages when DEFLATE loses. Decode times measure a full
in-memory Python scan, not random access or engine latency.
"""
import argparse
import itertools
import json
import re
import statistics
import struct
import sys
import time
import zlib
from collections import Counter, defaultdict

BLOCK = 128
PAGE = 32
MAGIC = b"SP13"
TAILS = ("varint", "packed", "adaptive")
MAX_DOCS = 100_000
MAX_TOKENS = 1_000_000
MAX_BYTES = 64 << 20
WORD = re.compile(r"\w+")


def check(ok, message="malformed diagnostic index"):
    if not ok:
        raise ValueError(message)


def index_rows(lines):
    postings = defaultdict(list)
    docs = total = tokens = 0
    for line_no, line in enumerate(lines, 1):
        total += len(line)
        check(total <= MAX_BYTES, "split JSONL input above 64 MiB")
        if not line.strip():
            continue
        row = json.loads(line)
        text = row.get("text", row.get("body")) if isinstance(row, dict) else None
        check(isinstance(text, str), f"line {line_no} requires a text or body string")
        check(len(text.encode()) <= 2 << 20, f"line {line_no} exceeds 2 MiB of text")
        check(docs < MAX_DOCS, "split inputs above 100,000 documents")
        positions = defaultdict(list)
        for pos, term in enumerate(WORD.finditer(text)):
            tokens += 1
            check(tokens <= MAX_TOKENS, "split inputs above one million tokens")
            positions[term.group().lower().encode()].append(pos)
        for term, offsets in positions.items():
            postings[term].append((docs, offsets))
        docs += 1
    check(docs, "expected at least one JSONL document")
    return docs, dict(sorted(postings.items()))


def uint(n):
    out = bytearray()
    while n >= 128:
        out.append((n & 127) | 128)
        n >>= 7
    out.append(n)
    return bytes(out)


def frame(data):
    return uint(len(data)) + data


class Reader:
    def __init__(self, data):
        self.data, self.i = data, 0

    def take(self, n):
        i = self.i
        self.i += n
        check(0 <= n and self.i <= len(self.data))
        return self.data[i:self.i]

    def byte(self):
        check(self.i < len(self.data))
        self.i += 1
        return self.data[self.i - 1]

    def uint(self):
        result = 0
        for shift in range(0, 35, 7):
            b = self.byte()
            result |= (b & 127) << shift
            if b < 128:
                check(not shift or b)
                return result
        raise ValueError("oversized integer")

    def frame(self):
        return self.take(self.uint())

    def end(self):
        check(self.i == len(self.data))


def prefix(prev, term):
    n = 0
    while n < min(len(prev), len(term)) and prev[n] == term[n]:
        n += 1
    suffix = len(term) - n
    out = bytearray([(min(n, 15) << 4) | min(suffix, 15)])
    for length in (n, suffix):
        if length >= 15:
            out.extend(uint(length - 15))
    out.extend(term[n:])
    return out


def read_prefix(src, prev):
    tag = src.byte()
    common, n = tag >> 4, tag & 15
    if common == 15:
        common += src.uint()
    if n == 15:
        n += src.uint()
    check(common <= len(prev) and n)
    return prev[:common] + src.take(n)


def gaps(values):
    prev = -1
    for x in values:
        yield x - prev - 1
        prev = x


def positions(offsets):
    return b"".join(map(uint, gaps(offsets)))


def read_positions(src, count):
    check(1 <= count <= MAX_TOKENS)
    offsets = []
    pos = -1
    for _ in range(count):
        pos += src.uint() + 1
        check(pos < MAX_TOKENS)
        offsets.append(pos)
    return offsets


def singleton(post, inline):
    # The pointer layout puts a compact frequency flag in the document ID.
    # Inline reuses the dictionary's low singleton bit and charges the extra
    # shift in the ID. Both layouts retain every occurrence in the document.
    doc, offsets = post
    n = len(offsets)
    encoded = ((doc << 1) | int(n > 1)) << int(inline)
    return uint(encoded) + (uint(n - 2) if n > 1 else b"") + positions(offsets)


def read_singleton(src, code):
    count = src.uint() + 2 if code & 1 else 1
    return [(code >> 1, read_positions(src, count))]


def packed(values):
    width = max(values).bit_length()
    bits = 0
    for x in reversed(values):
        bits = (bits << width) | x
    return bytes([width]) + bits.to_bytes((len(values) * width + 7) // 8, "little")


def lane(values, uniform, tail, stats):
    # The count is implied by DF. Full blocks always carry a width byte.
    # Fixed varint tails omit the tag. Adaptive tails must pay for it.
    full = len(values) == BLOCK
    label = "full" if full else "tail"
    stats[label + "_lanes"] += 1
    same = min(values) == max(values)
    if same:
        stats[label + ("_uniform_nonzero" if values[0] else "_all_zero")] += 1
    if not full and tail == "varint":
        stats["tail_varint"] += 1
        return b"".join(map(uint, values))
    best = packed(values)
    kind = "packed"
    if (uniform if full else tail == "adaptive") and same and values[0]:
        x = values[0]
        # 0..32 bits, 33 tagged varints, 34..254 equal values, 255 escape.
        candidate = bytes([33 + x]) if x <= 221 else b"\xff" + uint(x)
        if len(candidate) < len(best):
            best, kind = candidate, "uniform"
    if not full and tail == "adaptive":
        candidate = b"\x21" + b"".join(map(uint, values))
        if len(candidate) < len(best):
            best, kind = candidate, "varint"
    stats[label + "_" + kind] += 1
    return best


def read_lane(src, n, uniform, tail):
    if n < BLOCK and tail == "varint":
        return [src.uint() for _ in range(n)]
    tag = src.byte()
    if tag == 33:
        check(n < BLOCK and tail == "adaptive")
        return [src.uint() for _ in range(n)]
    if tag > 33:
        check(uniform if n == BLOCK else tail == "adaptive")
        value = src.uint() if tag == 255 else tag - 33
        return [value] * n
    data = int.from_bytes(src.take((n * tag + 7) // 8), "little")
    mask = (1 << tag) - 1
    check(data >> (tag * n) == 0)
    return [(data >> (tag * i)) & mask for i in range(n)]


def external(posts, uniform, tail, parts, stats):
    out = bytearray()
    deltas = list(gaps(d for d, _ in posts))
    for start in range(0, len(posts), BLOCK):
        rows = posts[start:start+BLOCK]
        label = "full" if len(rows) == BLOCK else "tail"
        ids = lane(deltas[start:start+BLOCK], uniform, tail, stats)
        tf = lane([len(p) - 1 for _, p in rows], uniform, tail, stats)
        offsets = b"".join(positions(p) for _, p in rows)
        parts[label + "_doc_gaps"] += len(ids)
        parts[label + "_tf_minus_one"] += len(tf)
        parts["positions"] += len(offsets)
        if start + BLOCK < len(posts):
            skip = uint(rows[-1][0]) + uint(len(ids) + len(tf) + len(offsets))
            out.extend(skip)
            parts["skips"] += len(skip)
        out.extend(ids)
        out.extend(tf)
        out.extend(offsets)
    return out


def read_external(src, df, uniform, tail):
    rows = []
    doc = -1
    for start in range(0, df, BLOCK):
        n = min(BLOCK, df - start)
        skip = start + BLOCK < df
        if skip:
            last, size = src.uint(), src.uint()
            end = src.i + size
        ids = read_lane(src, n, uniform, tail)
        tf = read_lane(src, n, uniform, tail)
        for gap, count in zip(ids, tf):
            doc += gap + 1
            rows.append((doc, read_positions(src, count + 1)))
        if skip:
            check(src.i == end and last == doc, "invalid block skip")
    return rows


def encode_page(items, inline, uniform, tail, parts, stats):
    meta, payload = bytearray(), bytearray()
    prev = None
    for term, posts in items:
        if prev is not None:
            code = prefix(prev, term)
            parts["front_coded_terms"] += len(code)
            meta.extend(code)
        prev = term
        df = len(posts)
        if df == 1:
            body = singleton(posts[0], inline)
            parts["singleton_inline" if inline else "singleton_payload"] += len(body)
            if inline:
                meta.extend(body)
                continue
        else:
            body = external(posts, uniform, tail, parts, stats)
        # A compact delta pointer: the next start is this start + length.
        pointer = uint(((len(body) - 1) << 1) | int(df > 1))
        if df > 1:
            pointer += uint(df - 2)
        parts["singleton_pointers" if df == 1 else "other_pointers_and_df"] += len(pointer)
        meta.extend(pointer)
        payload.extend(body)
    parts["page_splits"] += len(uint(len(meta)))
    return frame(meta) + payload


def encode(docs, mapping, inline, uniform, tail):
    flags = int(inline) | (int(uniform) << 1) | (TAILS.index(tail) << 2)
    header = MAGIC + bytes([flags, PAGE, BLOCK]) + uint(docs) + uint(len(mapping))
    parts = Counter(header=len(header))
    stats = Counter()
    keys = list(mapping)
    raw_dir, stored_dir = bytearray(), bytearray()
    raw_pages, stored_pages = bytearray(), bytearray()
    for start in range(0, len(keys), PAGE):
        batch = [(k, mapping[k]) for k in keys[start:start+PAGE]]
        page = encode_page(batch, inline, uniform, tail, parts, stats)
        checksum = struct.pack("<I", zlib.crc32(page))
        raw = b"\x00" + checksum + page
        compressed = b"\x01" + checksum + zlib.compress(page, 6)
        stored = compressed if len(compressed) < len(raw) else raw
        stats["deflated_pages"] += int(stored is compressed)
        restart = frame(keys[start])
        raw_dir.extend(restart + uint(len(raw)))
        stored_dir.extend(restart + uint(len(stored)))
        parts["page_flags_and_crc"] += 5
        raw_pages.extend(raw)
        stored_pages.extend(stored)
    parts["restart_directory"] = len(raw_dir)
    raw = header + raw_dir + raw_pages
    stored = header + stored_dir + stored_pages
    check(sum(parts.values()) == len(raw), "byte accounting mismatch")
    return raw, stored, dict(parts), dict(stats)


def decode(blob):
    # This reader is only called on the diagnostic's own in-memory output.
    source = Reader(blob)
    check(source.take(len(MAGIC)) == MAGIC)
    flags = source.byte()
    check(flags < 12 and source.byte() == PAGE and source.byte() == BLOCK)
    inline, uniform, tail = flags & 1, flags & 2, TAILS[flags >> 2]
    docs, terms = source.uint(), source.uint()
    check(docs <= MAX_DOCS and terms <= MAX_TOKENS)
    directory = [(source.frame(), source.uint()) for _ in range(0, terms, PAGE)]
    restored = {}
    prev = b""
    for first, length in directory:
        page = Reader(source.take(length))
        mode, crc = page.byte(), page.take(4)
        check(mode in (0, 1))
        data = page.data[page.i:]
        raw = zlib.decompress(data) if mode else data
        check(crc == struct.pack("<I", zlib.crc32(raw)), "page checksum mismatch")
        payload = Reader(raw)
        meta = Reader(payload.frame())
        for i in range(min(PAGE, terms - len(restored))):
            term = read_prefix(meta, prev) if i else first
            check(term > prev, "term order mismatch")
            prev = term
            code = meta.uint()
            if inline and not code & 1:
                posts = read_singleton(meta, code >> 1)
            else:
                df = meta.uint() + 2 if code & 1 else 1
                check(df <= docs)
                body = Reader(payload.take((code >> 1) + 1))
                if df == 1:
                    posts = read_singleton(body, body.uint())
                else:
                    posts = read_external(body, df, uniform, tail)
                body.end()
            check(posts[-1][0] < docs)
            restored[term] = posts
        meta.end()
        payload.end()
    check(len(restored) == terms)
    source.end()
    return docs, restored


def savings(rows):
    """Signed deltas with exactly one codec decision changed at a time."""
    at = {(r["singleton"], r["full"], r["tail"]): r for r in rows}
    baseline = at["pointer", "packed", "varint"]
    inline = at["inline", "packed", "varint"]
    packed_tail = at["inline", "packed", "packed"]
    adaptive = at["inline", "packed", "adaptive"]
    uniform = at["inline", "uniform", "adaptive"]
    steps = [
        ("inline_singletons", baseline, inline),
        ("pack_tails", inline, packed_tail),
        ("adapt_tails", packed_tail, adaptive),
        ("allow_uniform_full_blocks", adaptive, uniform),
    ]
    return {name: {k: before[k] - after[k] for k in ("raw_bytes", "stored_bytes")}
            for name, before, after in steps}


def experiment(lines, repeats=1):
    docs, mapping = index_rows(lines)
    rows = []
    for inline, uniform, tail in itertools.product((False, True), (False, True), TAILS):
        raw, stored, parts, stats = encode(docs, mapping, inline, uniform, tail)
        reference = (docs, mapping)
        check(decode(raw) == reference, "raw posting mismatch")
        elapsed = []
        for _ in range(repeats):
            start = time.perf_counter_ns()
            rebuilt = decode(stored)
            elapsed.append((time.perf_counter_ns() - start) / 1e6)
            check(rebuilt == reference, "compressed posting mismatch")
            del rebuilt
        rows.append(dict(singleton="inline" if inline else "pointer",
                         full="uniform" if uniform else "packed", tail=tail,
                         raw_bytes=len(raw), stored_bytes=len(stored),
                         stored_scan_ms_median=round(statistics.median(elapsed), 3),
                         raw_breakdown=parts, counts=stats))
    winner = min(rows, key=lambda row: row["stored_bytes"])
    return dict(scope="body token positions, Python Unicode word runs + lowercase",
                documents=docs, terms=len(mapping),
                singleton_terms=sum(len(v) == 1 for v in mapping.values()),
                postings=sum(map(len, mapping.values())),
                tokens=sum(len(p) for v in mapping.values() for _, p in v),
                prefix_terms=PAGE, posting_block=BLOCK, decode_repeats=repeats,
                storage="raw or zlib level 6 per page, including CRC and directory",
                best_stored={k: winner[k] for k in ("singleton", "full", "tail", "stored_bytes")},
                incremental_bytes_saved=savings(rows),
                exact_round_trip=True, variants=rows)


def self_test():
    for value in (0, 1, 127, 128, 16383, 16384, 2**32-1):
        reader = Reader(uint(value))
        check(reader.uint() == value)
        reader.end()
    for n in (1, 2, 3, 31, 127, 128):
        for values in ([0]*n, [1]*n, [221]*n, [222]*n, [40000]*n, [i*i for i in range(n)]):
            for uniform, tail in itertools.product((False, True), TAILS):
                src = Reader(lane(values, uniform, tail, Counter()))
                check(read_lane(src, n, uniform, tail) == values)
                src.end()
    lines = []
    for i in range(260):
        text = f"all twice twice الْعربية key_with_a_very_long_shared_prefix_{i} "
        if i % 2:
            text += "odd "
        if i == 0:
            text += " É é única única única"
        lines.append(json.dumps(dict(body=text)).encode())
    report = experiment(lines)
    check(len(report["variants"]) == 12 and report["singleton_terms"] >= 260)
    check(any(r["counts"].get("full_uniform", 0) for r in report["variants"]))
    check(any(r["raw_breakdown"].get("skips", 0) for r in report["variants"]))
    for row in report["variants"]:
        counts = row["counts"]
        for label in ("full", "tail"):
            chosen = sum(counts.get(label + "_" + codec, 0)
                         for codec in ("packed", "varint", "uniform"))
            check(chosen == counts[label + "_lanes"])
    docs, mapping = index_rows([b'{"text":"a b a"}', b'{"text":""}'])
    check(mapping == {b"a": [(0, [0, 2])], b"b": [(0, [1])]})
    raw, _, _, _ = encode(docs, mapping, True, True, "adaptive")
    for damaged in (raw[:-1], raw + b"x", raw[:-1] + bytes([raw[-1] ^ 1])):
        try:
            decode(damaged)
        except ValueError:
            continue
        raise AssertionError("corrupt page accepted")
    check(experiment([b'{"text":""}'])["terms"] == 0)
    return dict(self_test="passed", variants=12, synthetic_docs=260)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--documents", help="JSONL file path or - for stdin")
    source.add_argument("--self-test", action="store_true")
    parser.add_argument("--repeats", type=int, default=1, help="timed scans per variant, 1..9")
    args = parser.parse_args()
    if not 1 <= args.repeats <= 9:
        parser.error("--repeats must be between 1 and 9")
    try:
        if args.self_test:
            result = self_test()
        elif args.documents == "-":
            result = experiment(sys.stdin.buffer, args.repeats)
        else:
            with open(args.documents, "rb") as stream:
                result = experiment(stream, args.repeats)
    except (ValueError, OSError) as exc:
        parser.error(str(exc))
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
