"""One-CPU replay of the same stream on full 0.17a and both Balanced builds.

python3 -I benchmarks/evaluate18.py ./sift ./sift-previous --output evaluate18.json
Add --fixture-only to run without networking. Only the WET test needs GNU time.
The small multilingual test has fixed, task-based grades authored independently
of engine output. It is synthetic and has no external human annotations.
"""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from math import log2
import os
from pathlib import Path
import sqlite3
from statistics import mean, median
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
RAM = ("--ram-mib", "4096")
PREVIOUS = "51f1944a98d25061357734e17f1bb7d8d4c095bf"
BALANCED = ("prior", "current")
# Intent, short query, quoted phrase, and four documents in decreasing grade.
# Grades: 3 directly answers, 2 actionable partial answer, 1 background, 0
# distractor. All documents outside the given intent also have grade zero.
# Shuffle the records before indexing to avoid a document-ID tie advantage.
TASKS = [
    ("ar", "Find public library hours", "ساعات المكتبة", "المكتبة العامة",
     "متى نقرأ في بغداد؟|ساعات المكتبة العامة من التاسعة إلى الخامسة كل يوم عدا الجمعة.",
     "أوقات الزيارة|تبدأ ساعات عمل المكتبة العامة عند التاسعة صباحا.",
     "دليل المدينة|تقع المكتبة العامة قرب النهر وستعلن ساعات العمل قريبا.",
     "ساعات المكتبة القديمة|بيع ساعات حائط من مبنى المكتبة بعد الترميم."),
    ("ar", "Plant date palms in spring", "زراعة النخيل", "زراعة النخيل",
     "دليل البستان|أفضل وقت في الربيع من أجل زراعة النخيل هو شهر آذار بعد زوال البرد.",
     "إرشادات|تحتاج زراعة فسائل النخيل إلى تربة جيدة الصرف.",
     "تاريخ الزراعة|تشتهر البصرة بمهنة زراعة النخيل منذ قرون.",
     "معرض زراعة النخيل|المعرض الفني يعرض لوحات ورسومات للبيع."),
    ("en", "Repair a flat bicycle tube", "bicycle puncture", "flat tire",
     "Patching a tube|To fix a bicycle puncture, remove the tube from the flat tire, roughen, patch and inflate.",
     "Locate a leak|Dunk the bicycle tube in water to find a puncture in a flat tire.",
     "Glossary|A puncture may leave a bicycle with a flat tire.",
     "Bicycle puncture|Flat tire is the name of the band's new song."),
    ("en", "Find the last ferry departure", "ferry departure", "last ferry",
     "Evening schedule|The last ferry leaves at 22:10. Check in before departure.",
     "Port notice|The last ferry departure is after sunset on weekdays only.",
     "Harbor|Ask at the ferry office about the departure board.",
     "Last ferry|An essay on the departure of summer and life by the shore."),
    ("fr", "Reserve an overnight train ticket", "train billet", "train de nuit",
     "Réservation|Pour acheter un billet de train de nuit, choisissez le trajet puis une couchette.",
     "Tarifs|Au guichet le billet du train de nuit coûte trente euros.",
     "Historique|Un ancien billet de train est exposé dans la gare.",
     "Train de nuit|Ce billet critique un roman sur un voyage imaginaire."),
    ("fr", "Opening dates for the rose garden", "jardin ouverture", "jardin des roses",
     "Visite|Le jardin des roses annonce son ouverture le premier avril.",
     "Parcs|Le jardin des roses prévoit une ouverture au printemps.",
     "Promenade|Consultez la ville pour la date d’ouverture du jardin.",
     "Jardin des roses|Ouverture musicale composée pour piano en 1920."),
    ("es", "Make bread with sourdough starter", "pan masa", "masa madre",
     "Receta|Para preparar pan combina masa madre, harina y agua. Deja fermentar y hornea.",
     "Preparación|Alimenta la masa madre antes de hacer pan.",
     "Historia del pan|La masa madre se utilizaba desde la antigüedad.",
     "Masa madre|La película se presentó en el cine Pan."),
    ("es", "Find the airport bus route", "autobús aeropuerto", "al aeropuerto",
     "Ruta directa|El autobús 55 va al aeropuerto desde la plaza central.",
     "Billetes|El autobús al aeropuerto sale de la estación principal.",
     "Movilidad|La ciudad anuncia cambios para el autobús del aeropuerto.",
     "Autobús al aeropuerto|Una novela sobre dos amigos que deciden viajar."),
    ("de", "Reset an account password", "passwort konto", "passwort ändern",
     "Anleitung|Im Konto unter Sicherheit auf Passwort ändern klicken und danach speichern.",
     "Zugang|Vor dem Passwort ändern muss das Konto bestätigt sein.",
     "Datenschutz|Ein sicheres Passwort schützt das Konto.",
     "Passwort ändern|Das Konto der Theatergruppe finanziert ein neues Stück."),
    ("de", "Rent a bicycle at the station", "fahrrad bahnhof", "am bahnhof",
     "Verleih|Ein Fahrrad am Bahnhof mieten Sie am Schalter neben Gleis zwei.",
     "Preise|Ein Fahrrad kostet am Bahnhof acht Euro pro Tag.",
     "Verkehr|Am Bahnhof steht ein Fahrrad im Schaufenster.",
     "Fahrrad am Bahnhof|Fotografie aus dem Museumskatalog."),
    ("ru", "Find museum opening hours", "музей часы", "часы работы",
     "Расписание|Музей открыт с десяти до шести. Часы работы указаны у входа.",
     "Посещение|Музей закрыт по понедельникам. Часы работы меняются летом.",
     "Туризм|Уточните часы работы перед поездкой в музей.",
     "Часы и музей|Выставка старинных карманных часов."),
    ("ru", "Where to buy a train ticket", "билет поезд", "на поезд",
     "Инструкция|Купить билет на поезд можно онлайн или в кассе вокзала.",
     "Оплата|В кассе билет на поезд можно оплатить картой.",
     "Поездка|Сохраните билет на поезд до конца пути.",
     "Билет на поезд|Песня из нового альбома."),
]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def call(binary, store, *args):
    return json.loads(subprocess.check_output([binary, "--dir", store, *RAM, *args],
                                              env=ENV, timeout=600))


def publish(binary, store, count):
    start = time.monotonic()
    report = call(binary, store, "--snapshot-timeout", "240", "atlas", "refresh")
    elapsed = time.monotonic() - start
    require(report["documents"] == count, "wrong publication size")
    stats = call(binary, store, "stats")
    require(stats["atlas"]["pending_ranges"] == 0 and stats["atlas"]["publication"] > 0,
            "incomplete publication")
    return dict(seconds=elapsed, report=report)


def scores(grades):
    dcg = sum((2**g - 1) / log2(i + 2) for i, g in enumerate(grades[:10]))
    return dict(ndcg10=dcg / (7 + 3 / log2(3) + 1 / log2(4)),
                mrr10=next((1 / (i + 1) for i, g in enumerate(grades[:10]) if g >= 2), 0.0))


def multilingual(root, engines):
    import random
    base = "https://fixture.example.test/"
    docs = []
    queries = []
    grades = {}
    for i, (lang, intent, query, phrase, *items) in enumerate(TASKS):
        require(len(items) == 4, "incomplete labels")
        queries.extend([dict(intent=i, lang=lang, q=q, phrase=literal)
                        for q, literal in ((query, False), (f'"{phrase}"', True))])
        for grade, text in zip((3, 2, 1, 0), items):
            title, body = text.split("|")
            url = base + str(len(docs))
            grades[i, url] = grade
            docs.append(dict(url=url, lang=lang, title=title, text=body,
                             quality=.75, timestamp=1700000000))
    random.Random(180).shuffle(docs)
    source = root / "graded.jsonl"
    source.write_text("".join(json.dumps(d) + "\n" for d in docs))
    result = dict(kind="synthetic author-assigned grades", documents=len(docs),
                  corpus_sha256=sha256(source.read_bytes()).hexdigest(),
                  intents=[t[1] for t in TASKS], queries=queries, engines={})
    for name, (binary, flags) in engines.items():
        store = root / ("graded-" + name)
        row = call(binary, store, *flags, "import", source, "--tier", "auto")
        require(row["indexed"] == len(docs), "incomplete multilingual fixture")
        call(binary, store, "pack")
        if flags:
            publish(binary, store, len(docs))
        samples = []
        for probe in queries:
            page = call(binary, store, "search", "--lexical", "--", probe["q"])
            urls = [h["url"] for h in page["results"]]
            require(len(set(urls)) == len(urls) <= 10 and all(u.startswith(base) for u in urls),
                    "invalid multilingual results")
            ranking = [grades.get((probe["intent"], url), 0) for url in urls]
            samples.append(dict(grades=ranking, atlas=page.get("engine") == "atlas-balanced",
                                **scores(ranking)))

        def summary(indices):
            return {key: mean(samples[i][key] for i in indices) for key in ("ndcg10", "mrr10")}

        report = dict(overall=summary(range(len(samples))),
                      phrases=summary([i for i, q in enumerate(queries) if q["phrase"]]),
                      by_language={lang: summary([i for i, q in enumerate(queries) if q["lang"] == lang])
                                   for lang in sorted({q["lang"] for q in queries})},
                      atlas_queries=sum(s["atlas"] for s in samples), samples=samples)
        # Recrawl exactly one Arabic URL and verify both withdrawal and insertion.
        patch = root / "replacement.jsonl"
        url = base + "0"
        patch.write_text(json.dumps(dict(url=url, timestamp=1700000001, lang="ar", quality=.75,
                                         title="الدوام", text="توقيت الزيارة المسائية تغير هذا الأسبوع.")) + "\n")
        require(call(binary, store, *flags, "import", patch)["updated"] == 1, "failed recrawl")
        if flags:
            report["recrawl"] = publish(binary, store, len(docs))
            require(report["recrawl"]["report"]["compiled_documents"] == 1, "unexpected rebuild")
        for q, present in [('"المكتبة العامة"', False), ('"الزيارة المسائية"', True)]:
            page = call(binary, store, "search", "--lexical", "--", q)
            require((url in [h["url"] for h in page["results"]]) == present, "stale Arabic hit")
        require(call(binary, store, "check")["integrity"] == "ok", "multilingual integrity check")
        result["engines"][name] = report
        print("GRADED18", name, report["overall"], report["atlas_queries"], flush=True)
    require(scores([3, 2, 1]) == dict(ndcg10=1., mrr10=1.) and scores([])["ndcg10"] == 0,
            "graded metric endpoints")
    return result


def size(store, count):
    from live17 import atlas_files
    path = store / "sift.sqlite3"
    files = {} if store.name == "full" else atlas_files(store)
    if store.name != "full":
        require(len(files) >= 2, "expected multiple published Atlas files")
    atlas = sum(v[1] for v in files.values())
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        used, = db.execute("SELECT (page_count-freelist_count)*page_size FROM pragma_page_count(),"
                           "pragma_freelist_count(),pragma_page_size()").fetchone()
        tables = dict(db.execute("SELECT s.tbl_name, SUM(d.pgsize) FROM dbstat d "
                                 "JOIN sqlite_schema s ON s.name=d.name "
                                 "GROUP BY s.tbl_name ORDER BY s.tbl_name"))
    total = sum(p.stat().st_size for p in store.rglob("*") if p.is_file())
    return dict(directory_bytes=total, directory_bytes_per_page=total/count,
                snapshot_bytes=atlas, snapshot_bytes_per_page=atlas/count, files=len(files),
                db_bytes=used, db_bytes_per_page=used/count, table_bytes=tables)


def compare_readers(root, engines, questions, repeats, expected):
    from live17 import call as timed_call, overlap, usage, ROUNDS
    count = len(questions) * repeats
    args = ("bench", "--iterations", str(count),
            *(a for query in questions for a in ("--query", query)))
    samples = {k: [] for k in BALANCED}
    warm = {}
    for i in range(ROUNDS):
        for name in (BALANCED if i % 2 == 0 else reversed(BALANCED)):
            logfile = root / "reader.time"
            row = timed_call(engines[name][0], root / name, *args, log=logfile)
            timing = usage(logfile)
            require(row["queries"] == questions and row["warmup"] == len(questions)
                    and row["iterations"] == count, "reader workload drift")
            require(0 < row["atlas_queries"] <= count, "Atlas did not handle any timed query")
            actual = row["warm_ids"]
            require(len(actual) == len(questions)
                    and all(len(set(ids)) == len(ids) <= 10 for ids in actual), "invalid results")
            warm.setdefault(name, actual)
            sample = {k: row[k] for k in ("queries_per_second", "p50_us", "p95_us",
                                          "p99_us", "results_returned", "atlas_queries", "iterations")}
            sample.update(peak_rss_kib=timing["peak_rss_kib"], process_wall_s=timing["wall_s"],
                          changed_top_tens=sum(a != b for a, b in zip(warm[name], actual)))
            samples[name].append(sample)
    medians = {k: {field: median(row[field] for row in rows) for field in rows[0]}
               for k, rows in samples.items()}
    agreement = {k: overlap(expected, actual) for k, actual in warm.items()}
    diffs = {k: [i for i, (a, b) in enumerate(zip(expected, results)) if a != b]
             for k, results in warm.items()}
    return dict(rounds=samples, medians=medians, agreement=agreement, differences=diffs,
                prior_vs_current=overlap(warm["prior"], warm["current"]))


def web(root, engines):
    from live17 import validation11, delta, DOCS_SHA256, PROBES, QUERIES, EXPECTED
    from web16 import identity
    root.mkdir()
    stores = {name: root / name for name in engines}
    plans = {name: (binary, ("--staged", *RAM, *flags), False)
             for name, (binary, flags) in engines.items()}
    archive, wall, ingest = validation11.ingest(root, plans, stores, True)
    require(all(all(row[k] == v for k, v in EXPECTED.items()) for row in ingest.values()),
            "WET input drift")
    count = EXPECTED["indexed"]
    out = dict(archive=archive, documents=count, fanout_s=wall, queries=PROBES, ingest=ingest,
               builds={}, sizes={}, tests={}, updates={})
    for name, (binary, flags) in engines.items():
        store = stores[name]
        call(binary, store, "pack")
        if flags:
            out["builds"][name] = publish(binary, store, count)
        require(call(binary, store, "check")["integrity"] == "ok", "integrity failure")
        require(call(binary, store, "stats")["documents"] == count, "document count mismatch")
        if name == "full":
            with closing(sqlite3.connect((store / "sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
                digest = sha256()
                for row in db.execute("SELECT id,url,hex(digest) FROM docs ORDER BY id"):
                    digest.update((json.dumps(row, separators=(",", ":")) + "\n").encode())
                out["docs_sha256"] = digest.hexdigest()
                require(out["docs_sha256"] == DOCS_SHA256, "full index identity changed")
        expanded, _ = identity(store)
        require(out.setdefault("expanded_sha256", expanded) == expanded,
                "ordered URLs, IDs or body hashes differ")
        out["sizes"][name] = size(store, count)
        print("SIZE18", name, out["sizes"][name]["directory_bytes_per_page"], flush=True)
    reference = [[r["id"] for r in call(engines["full"][0], stores["full"],
                  "search", "--lexical", "--limit", "10", "--", q)["results"]] for q in PROBES]
    require(sum(map(len, reference)) == 1045 and PROBES[:len(QUERIES)] == list(QUERIES),
            "reference drift")
    for group, questions, repeats in (("original", list(QUERIES), 50), ("extended", PROBES, 10)):
        row = compare_readers(root, engines, questions, repeats, reference[:len(questions)])
        out["tests"][group] = row
        print("WEB18", group, row["medians"], row["agreement"], flush=True)
    for name in BALANCED:
        out["updates"][name] = delta(engines[name][0], stores[name])
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--fixture-only", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    current = args.candidate.resolve(strict=True)
    previous = args.previous.resolve(strict=True)
    engines = {"full": (previous, ()), "prior": (previous, ("--balanced",)),
               "current": (current, ("--balanced",))}
    versions = {k: sha256(binary.read_bytes()).hexdigest() for k, (binary, _) in engines.items()}
    if not args.fixture_only:
        require(versions["prior"] != versions["current"], "identical comparison binaries")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    out = dict(cpu=cpu, revision=os.environ.get("GITHUB_SHA"), ram_mib=4096,
               baseline_revision=os.environ.get("PREVIOUS"), versions=versions)
    if out["baseline_revision"] is not None:
        require(out["baseline_revision"] == PREVIOUS, "unexpected reference revision")
    with TemporaryDirectory(prefix="sift-evaluate-") as directory:
        root = Path(directory).resolve()
        out["multilingual"] = multilingual(root, engines)
        if not args.fixture_only:
            out["web"] = web(root / "wet", engines)
    args.output.write_text(json.dumps(out, indent=2, allow_nan=False, ensure_ascii=False) + "\n",
                           encoding="utf-8")


if __name__ == "__main__":
    main()
