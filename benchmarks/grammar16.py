"""Lossless bounded document programs, shared positional postings and phrase search.

Python 3.10+ standard library. Local XQuAD data by Artetxe, Ruder and
Yogatama, CC BY-SA 4.0, https://github.com/google-deepmind/xquad .
"""
import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from hashlib import sha256
import json
import math
from pathlib import Path
import re
import struct
import sys
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tensor13 import dataset, HASHES

HEADER = struct.Struct("<4sIII")
MAGIC = b"SG16"
MAX_BYTES = 2 << 20
MAX_DOCS = 8192
MAX_TOKENS = 100000
MAX_RULES = 4096
WORD = re.compile(r"\w+", re.UNICODE)
MARKER = 255  # illegal in any well-formed UTF-8 string


def require(test, why):
    if not test:
        raise ValueError(why)


def terms(s):
    return tuple(m[0].casefold() for m in WORD.finditer(s))


def integer(i):
    require(0 <= i < 1 << 32, "invalid integer")
    b = bytearray()
    while i >= 128:
        b.append(128 | (i & 127))
        i >>= 7
    b.append(i)
    return bytes(b)


def number(data, pos):
    n = 0
    for shift in range(0, 35, 7):
        require(pos < len(data), "truncated integer")
        x = data[pos]
        pos += 1
        n |= (x & 127) << shift
        if x < 128:
            require(n < 1 << 32 and (not shift or x), "invalid integer encoding")
            return n, pos
    raise ValueError("integer overflow")


def frame(data):
    return integer(len(data)) + data


def chunks(s):
    # No split inside a Unicode word. Lead punctuation remains in the first
    # unit. Each subsequent unit starts on a word and ends before the next.
    at = [m.start() for m in WORD.finditer(s)]
    if not at:
        return [s.encode()] if s else []
    at[0] = 0
    at.append(len(s))
    return [s[a:b].encode() for a, b in zip(at, at[1:])]


def link(i, symbols):
    if i < len(symbols):
        return symbols[i:i+1]
    return bytes((MARKER,)) + integer(i-len(symbols))


def rules_for(docs, widths, estimated):
    counts, freq = Counter(), Counter()
    for doc in docs:
        local = Counter(b"".join(doc[i:i+w]) for w in widths
                        for i in range(len(doc)-w+1))
        counts.update(local)
        freq.update(local.keys())
    # Price candidates with the assumed link cost. The compiler checks
    # actual serialized sizes (including headers) before choosing a variant.
    def gain(x):
        return counts[x] * (len(x)-estimated) - len(frame(x))
    return sorted((x for x in counts if freq[x] >= 2 and gain(x) > 0),
                  key=lambda x: (-gain(x), -counts[x], x))[:MAX_RULES]


def plan(doc, widths, ids, symbols):
    # Minimum raw stream length for this dictionary by backward DP.
    n = len(doc)
    suffix = [0]*(n+1)
    choices = [None]*n
    for i in range(n-1, -1, -1):
        choice = len(doc[i])+suffix[i+1], i+1, doc[i]
        for width in widths:
            j = i+width
            if j <= n:
                rid = ids.get(b"".join(doc[i:j]))
                if rid is not None:
                    code = link(rid, symbols)
                    if len(code)+suffix[j] < choice[0]:
                        choice = len(code)+suffix[j], j, code
        suffix[i], end, op = choice
        choices[i] = end, op
    out = bytearray()
    i = 0
    while i < n:
        i, op = choices[i]
        out.extend(op)
    return bytes(out)


def ops(program, limit, symbols):
    # The compiler can assign bytes absent from all source texts to
    # one-byte references. Skip any embedded marker in a varint payload.
    commands = re.compile(b"[" + re.escape(symbols + bytes([MARKER])) + b"]")
    pos = 0
    while pos < len(program):
        match = commands.search(program, pos)
        if not match:
            yield program[pos:]
            return
        if match.start() > pos:
            yield program[pos:match.start()]
        pos = match.end()
        if program[pos-1] == MARKER:
            index, pos = number(program, pos)
            index += len(symbols)
        else:
            index = symbols.index(program[pos-1])
        require(index < limit, "bad reference")
        yield index


def compile_programs(docs, widths, proposals, symbols):
    # Keep only actually shared rules whose reuse pays for their frames.
    # Dropping or reordering a rule may change the next segmentation.
    rules = proposals
    for _ in range(4):
        ids = {x:i for i,x in enumerate(rules)}
        programs = [plan(d, widths, ids, symbols) for d in docs]
        count, freq = Counter(), Counter()
        for p in programs:
            c = Counter(x for x in ops(p, len(rules), symbols) if isinstance(x, int))
            count.update(c)
            freq.update(c.keys())
        retain = [i for i in count if freq[i] > 1 and
                  count[i]*(len(rules[i])-len(link(i, symbols))) > len(frame(rules[i]))]
        revised = [rules[i] for i in sorted(retain, key=lambda i:(-count[i], rules[i]))]
        if revised == rules:
            return rules, programs
        rules = revised
    ids = {x:i for i,x in enumerate(rules)}
    return rules, [plan(d, widths, ids, symbols) for d in docs]


def serialize(rules, programs, symbols=b""):
    raw = frame(symbols) + b"".join(frame(x) for x in rules) + b"".join(frame(x) for x in programs)
    header = HEADER.pack(MAGIC, len(rules), len(programs), len(raw))
    result = header + zlib.compress(raw, 9)
    return result + sha256(result).digest()


def decode(blob):
    require(HEADER.size+32 <= len(blob) <= 2*MAX_BYTES, "invalid length")
    require(sha256(blob[:-32]).digest() == blob[-32:], "digest mismatch")
    magic, k, n, size = HEADER.unpack_from(blob)
    require(magic == MAGIC and k <= MAX_RULES and 0 < n <= MAX_DOCS and
            size <= 2*MAX_BYTES, "invalid header")
    stream = zlib.decompressobj()
    raw = stream.decompress(blob[HEADER.size:-32], size+1)
    require(stream.eof and not stream.unused_data and len(raw) == size,
            "invalid compressed length")
    parts = []
    pos = 0
    for _ in range(k+n+1):
        length, pos = number(raw, pos)
        require(length <= len(raw)-pos, "truncated body")
        parts.append(raw[pos:pos+length])
        pos += length
    symbols = parts.pop(0)
    require(MARKER not in symbols and len(set(symbols)) == len(symbols), "bad symbols")
    require(pos == size and all(parts[:k]), "invalid dictionary")
    return parts[:k], parts[k:], symbols


class Index:
    def __init__(self, blob):
        rules, programs, symbols = decode(blob)
        # One inverted record per fragment and word, one occurrence record
        # per program use. Raw gaps are single-use fragments.
        self.k = len(rules)
        self.fragments = [x.decode() for x in rules]
        self.words = [terms(x) for x in self.fragments]
        require(sum(map(len, self.words)) <= MAX_TOKENS*2, "oversized dictionary")
        self.uses = [[] for _ in rules]
        self.lengths = []
        self.starts = []
        self.programs = []
        byte_counts = [len(x) for x in rules]
        expanded = tokens = 0
        for d, program in enumerate(programs):
            refs, starts = [], []
            pos = 0
            for op in ops(program, self.k, symbols):
                if isinstance(op, bytes):
                    ref = len(self.fragments)
                    self.fragments.append(op.decode())
                    self.words.append(terms(self.fragments[-1]))
                    byte_counts.append(len(op))
                    self.uses.append([])
                else:
                    ref = op
                expanded += byte_counts[ref]
                tokens += len(self.words[ref])
                require(expanded <= MAX_BYTES and tokens <= MAX_TOKENS, "program too large")
                if refs:
                    require(not (WORD.fullmatch(self.fragments[refs[-1]][-1]) and
                                 WORD.fullmatch(self.fragments[ref][0])), "split token")
                self.uses[ref].append((d, pos))
                starts.append(pos)
                refs.append(ref)
                pos += len(self.words[ref])
            self.lengths.append(pos)
            self.programs.append(refs)
            self.starts.append(starts)
        self.postings = defaultdict(list)
        for ref, row in enumerate(self.words):
            hits = defaultdict(list)
            for i, t in enumerate(row):
                hits[t].append(i)
            for t, offsets in hits.items():
                self.postings[t].append((ref, offsets))
        self.mass = {t:sum(len(self.uses[r])*len(offsets) for r,offsets in records)
                     for t, records in self.postings.items()}

    def body(self, d):
        require(0 <= d < len(self.programs), "bad document")
        return "".join(self.fragments[i] for i in self.programs[d])

    def tf(self, term):
        counts = Counter()
        for r, offsets in self.postings.get(term, ()):
            for d, _ in self.uses[r]:
                counts[d] += len(offsets)
        return counts

    def match(self, d, offset, q):
        if offset < 0 or offset+len(q) > self.lengths[d]:
            return False
        j = bisect_right(self.starts[d], offset)-1
        matched = 0
        while matched < len(q):
            local = offset + matched - self.starts[d][j]
            row = self.words[self.programs[d][j]]
            n = min(len(q)-matched, len(row)-local)
            if row[local:local+n] != q[matched:matched+n]:
                return False
            matched += n
            j += 1
        return True

    def phrase(self, q):
        require(q, "empty phrase")
        pivot = min(range(len(q)), key=lambda i:self.mass.get(q[i], 0))
        result = []
        for ref, positions in self.postings.get(q[pivot], ()):
            row = self.words[ref]
            for i in positions:
                start = i-pivot
                if start >= 0 and start+len(q) <= len(row):
                    # An internal match needs only one comparison, even if a
                    # hundred documents use this fragment.
                    if row[start:start+len(q)] == q:
                        result.extend((d, base+start) for d, base in self.uses[ref])
                else:
                    for d, base in self.uses[ref]:
                        if self.match(d, base+start, q):
                            result.append((d, base+start))
        return sorted(result)

    def posting_dump(self, include_uses=True):
        # Optional materialization accounting. All entries below are derived
        # in RAM during open. This independent compressed dump prices a
        # redundant copy including the lexicon and the reverse use lists.
        uses = self.uses if include_uses else ()
        out = bytearray(integer(len(uses)))
        for occurrences in uses:
            out.extend(integer(len(occurrences)))
            prev = 0
            for d, base in occurrences:
                out.extend(integer(d-prev)+integer(base))
                prev = d
        out.extend(integer(len(self.postings)))
        for term, records in sorted(self.postings.items()):
            out.extend(frame(term.encode())+integer(len(records)))
            prev = 0
            for r, offsets in records:
                out.extend(integer(r-prev)+integer(len(offsets)))
                prev = r
                for pos in offsets:
                    out.extend(integer(pos))
        data = zlib.compress(bytes(out), 9)
        payload = frame(data)
        return payload + sha256(payload).digest()


def build(texts, selector="auto"):
    require(0 < len(texts) <= MAX_DOCS and all(isinstance(s, str) for s in texts),
            "supply an array of strings")
    originals = [x.encode() for x in texts]
    require(sum(map(len, originals)) <= MAX_BYTES and
            sum(len(terms(s)) for s in texts) <= MAX_TOKENS, "input too large")
    docs = list(map(chunks, texts))
    control = serialize([], originals)
    trials = {}
    variants = []
    present = set(b"".join(originals))
    unused = bytes(i for i in range(255) if i not in present)
    for name, low, symbols, cost, limits in [
            ("phrases", 2, b"", 3, (64, 256, 1024)),
            ("mixed", 1, b"", 3, (64, 256, 1024)),
            ("short", 1, unused, 1, (64, 256, 1024, MAX_RULES))]:
        widths = tuple(w for w in (1,2,3,4,6,8,12,16,24,32) if w >= low)
        candidates = rules_for(docs, widths, cost)
        for limit in limits:
            tag = name+str(limit)
            rules, programs = compile_programs(docs, widths, candidates[:limit], symbols)
            blob = serialize(rules, programs, symbols)
            reopened, bytecode, table = decode(blob)
            for original, program in zip(originals, bytecode, strict=True):
                decoded = b"".join(reopened[op] if isinstance(op, int) else op
                                   for op in ops(program, len(reopened), table))
                require(decoded == original, "candidate reconstruction mismatch")
            trials[tag] = dict(bytes=len(blob), rules=len(rules), symbols=len(symbols))
            if rules:
                variants.append((len(blob), tag, blob))
    _, best, grammar = min(variants) if variants else (len(control), "literal", control)
    winner = best if len(grammar) < len(control) else "literal"
    chosen = control if selector == "literal" or selector == "auto" and winner == "literal" else grammar
    for item in (control, grammar):
        ix = Index(item)
        require(all(ix.body(d) == s for d,s in enumerate(texts)), "reconstruction mismatch")
    return chosen, dict(control_bytes=len(control), trials=trials, best_grammar=best,
                        grammar_bytes=len(grammar), winner=winner, chosen_bytes=len(chosen))


def score(q, counts, lengths):
    avg = sum(lengths)/len(lengths)
    scores = defaultdict(float)
    for term in sorted(set(q)):
        hits = counts(term)
        if not hits:
            continue
        idf = math.log((len(lengths)+1)/(len(hits)+0.5))
        for d, tf in hits.items():
            norm = 1.2*(0.25+0.75*lengths[d]/avg)
            scores[d] += idf*2.2*tf/(tf+norm)
    return sorted(scores.items(), key=lambda p:(-p[1],p[0]))


def verify(texts, questions, ix):
    rows = [terms(t) for t in texts]
    lengths = [len(row) for row in rows]
    require(lengths == ix.lengths, "token counts changed")
    direct = defaultdict(Counter)
    for d, row in enumerate(rows):
        for t, n in Counter(row).items():
            direct[t][d] = n
    require(direct.keys() == ix.postings.keys(), "vocabulary drift")
    for t, counts in direct.items():
        require(counts == ix.tf(t), "term frequency mismatch")
    hits = 0
    digest = sha256()
    for question, positive in questions:
        q = terms(question)
        gold = score(q, lambda t: direct.get(t, {}), lengths)
        test = score(q, ix.tf, ix.lengths)
        require(gold == test, "BM25 mismatch")
        ids = [d for d,_ in test[:10]]
        hits += positive in ids
        digest.update(frame(json.dumps(ids).encode()))
    # Exhaustively check phrase positions, overlapping occurrences and
    # every transition. Generate the oracle from the original documents.
    checked = cross = internal = 0
    for width in (2, 3, 5):
        expected = defaultdict(list)
        for d, row in enumerate(rows):
            cuts = set(ix.starts[d][1:])
            for pos in range(len(row)-width+1):
                expected[row[pos:pos+width]].append((d,pos))
                if any(pos+step in cuts for step in range(1, width)):
                    cross += 1
                elif ix.programs[d][bisect_right(ix.starts[d],pos)-1] < ix.k:
                    internal += 1
        for phrase, occurrences in expected.items():
            require(occurrences == ix.phrase(phrase), "phrase mismatch")
        checked += len(expected)
    return dict(words_verified=len(direct), questions_verified=len(questions),
                found_at_10=hits, top_ten_digest=digest.hexdigest(),
                phrases_verified=checked, crossing_occurrences=cross,
                internal_shared_occurrences=internal)


def experiment(lang, local):
    rows, questions = dataset(lang, local)
    texts = [p["context"] for p in rows]
    originals = [s.encode() for s in texts]
    blob, report = build(texts, "grammar")
    grammar = Index(blob)
    control = Index(serialize([], originals))
    require(grammar.k > 0, "no sharing on test set")
    stats = verify(texts, questions, grammar)
    require(stats["crossing_occurrences"] > 0 and stats["internal_shared_occurrences"] > 0,
            "missing phrase coverage")
    rules, programs, symbols = decode(blob)
    regular = len(control.posting_dump())
    shared = len(grammar.posting_dump())
    regular_forward = len(control.posting_dump(False))
    shared_forward = len(grammar.posting_dump(False))
    report.update(language=lang, dataset_sha256=HASHES[lang], documents=len(texts),
                  input_bytes=sum(map(len, originals)), shared_rules=len(rules),
                  shared_uses=sum(len(u) for u in grammar.uses[:grammar.k]),
                  dictionary_raw_bytes=len(frame(symbols))+sum(len(frame(x)) for x in rules),
                  programs_raw_bytes=sum(len(frame(x)) for x in programs),
                  direct_posting_dump_bytes=regular, grammar_posting_dump_bytes=shared,
                  direct_with_term_dump=report["control_bytes"]+regular_forward,
                  grammar_with_term_dump=len(blob)+shared_forward,
                  direct_with_dump=report["control_bytes"]+regular,
                  grammar_with_dump=len(blob)+shared, **stats)
    return report


def self_test():
    texts = ["Lead the red fox, the red fox, again.", "نور the red fox, end.",
             "the red fox, the red fox, the red fox, ", "💡", "", "a\0b\n\tدرّاج"]
    # Deliberately force several consecutive calls, a repeated reference
    # in the same document, control bytes and a phrase that spans 3 calls.
    rule = b"the red fox, "
    programs = [s.encode().replace(rule, b"\xff\0") for s in texts]
    blob = serialize([rule], programs)
    index = Index(blob)
    require(texts == [index.body(i) for i in range(len(texts))], "bad reconstruction")
    verify(texts, [("red", 0), ("نور", 1)], index)
    require(index.phrase(terms("fox the red fox the")) == [(2,2)], "crossing match lost")
    require(index.phrase(terms("red nonexistent")) == [], "false match")
    require(index.phrase(terms("fox the red fox end")) == [], "cross-document match")
    for item in (blob[:-1], blob+b"x", blob[:-1]+bytes([blob[-1]^1]),
                 serialize([rule],[b"\xff\x01"]), serialize([rule],[b"\xff"]),
                 serialize([b"a"],[b"b\xff\x00"]), serialize([], [b"\xf1"])):
        try:
            Index(item)
        except (ValueError, zlib.error):
            continue
        raise RuntimeError("accepted corrupt program")
    table = bytes(range(96))
    many = [("term%d " % i).encode() for i in range(512)]
    code = b"".join(link(i, table) for i in range(len(many)))
    require(Index(serialize(many, [code], table)).body(0).encode() == b"".join(many),
            "marker in variable-length operand")
    for case in (texts, ["", " ", "a", "🚲"], ["a a a a a a", "a a a a a a"]):
        packed, _ = build(case)
        verify(case, [], Index(packed))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    bench = sub.add_parser("bench")
    bench.add_argument("corpus", type=Path)
    sub.add_parser("self-test")
    writer = sub.add_parser("build")
    writer.add_argument("input", type=Path)
    writer.add_argument("output", type=Path)
    writer.add_argument("--selector", choices=("literal","grammar","auto"), default="auto")
    for name in ("search", "phrase", "read"):
        p = sub.add_parser(name)
        p.add_argument("index", type=Path)
        p.add_argument("query", type=int if name == "read" else str)
    args = parser.parse_args()
    if args.action in ("self-test", "bench"):
        self_test()
        report = {"self_test":"ok"}
        if args.action == "bench":
            report.update(zlib=zlib.ZLIB_RUNTIME_VERSION, python=sys.version.split()[0],
                          results=[experiment(lang, args.corpus) for lang in ("en","ar")])
    elif args.action == "build":
        require(args.input.stat().st_size <= 8*MAX_BYTES, "input too large")
        texts = json.loads(args.input.read_bytes())
        require(isinstance(texts,list), "input must be a JSON array")
        packed, report = build(texts, args.selector)
        with args.output.open("xb") as f:
            f.write(packed)
    else:
        require(args.index.stat().st_size <= 2*MAX_BYTES, "index too large")
        ix = Index(args.index.read_bytes())
        if args.action == "read":
            report = ix.body(args.query)
        elif args.action == "phrase":
            report = ix.phrase(terms(args.query))
        else:
            report = score(terms(args.query), ix.tf, ix.lengths)[:10]
    print(json.dumps(report, ensure_ascii=False, allow_nan=False, indent=2))


if __name__ == "__main__":
    main()
