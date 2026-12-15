"""Small offline acceptance test. Start the server only on loopback."""
from pathlib import Path
import importlib
import os
import sys
import tempfile
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))

def main(name):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with tempfile.TemporaryDirectory() as path:
        home = Path(path)
        source = home / "input.tsv"
        docs = {i: (f"https://bench.example/{i}", "record",
                    ("solar الطاقة بغداد" if i % 2 else "ocean") + f" energy sample term{i}")
                for i in range(1, 121)}
        source.write_text("".join(str(i)+"\t"+"\t".join(row)+"\n" for i,row in docs.items()),
                          encoding="utf8")
        data = home/"storage"
        data.mkdir()
        manifest = Path(__file__).resolve().parents[2] / "Cargo.toml"
        releases = {"sift09": "0.9.0", "sift10": "0.10.0", "sift11": "0.11.0",
                    "sift": tomllib.loads(manifest.read_text(encoding="utf8"))["package"]["version"]}
        if name in releases:
            engine = importlib.import_module("sift").Engine(data, cpu, name)
        else:
            engine = importlib.import_module(name).Engine(data, cpu)
        try:
            engine.build(source)
            print(name, engine.version, engine.count(), engine.storage(), flush=True)
            if name in releases:
                assert engine.version == releases[name], (name, engine.version, releases[name])
            assert engine.count() == len(docs)
            for k in (10,100):
                ids = engine.query(["solar","ocean"], k)
                assert len(set(ids)) == len(ids) == k and set(ids) <= docs.keys(), ids
            for word in ("solar","بغداد"):
                hits = engine.query([word], 10)
                print(word,hits,flush=True)
                assert len(hits)==10 and all(i % 2 for i in hits)
            if name != "pisa":
                for i in (1,53,120):
                    assert tuple(engine.get(i)) == docs[i], (i,engine.get(i))
        finally:
            engine.close()
    print("ACCEPTED",name,flush=True)

if __name__=="__main__":
    main(sys.argv[1])
