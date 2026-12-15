"""SQLite FTS5 using one external document table and a positional body index."""
from contextlib import closing
from pathlib import Path
import sqlite3


def reader(path):
    return closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True))


def disk_usage(root, path, packed=False):
    with reader(path) as db:
        # Include every posting B-tree, overflow page and implicit index,
        # separating document storage and unrelated application structures.
        index = None
        if db.execute("SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')").fetchone()[0]:
            index = db.execute("""
                SELECT sum(d.pgsize) FROM dbstat d JOIN sqlite_schema s ON s.name=d.name
                WHERE s.tbl_name GLOB 'fts_*' OR (? AND s.tbl_name GLOB 'packed_*')
            """, (packed,)).fetchone()[0]
            if not index:
                raise RuntimeError("missing index page accounting")
        used = db.execute("""
            SELECT (page_count - freelist_count) * page_size
            FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()
        """).fetchone()[0]
    return dict(total_bytes=sum(p.stat().st_size for p in root.rglob("*") if p.is_file()),
                index_bytes=index, live_database_bytes=used, main_file_bytes=path.stat().st_size)


class Engine:
    version = sqlite3.sqlite_version
    supports_mixed = True
    notes = ("SQLite FTS5 unicode61, external content, positional body only. "
             "Native rank BM25, optimize and VACUUM. Index includes FTS shadow "
             "B-trees, total includes WAL/SHM if present. Python sqlite3 client.")

    def __init__(self, root: Path, cpu: int):
        self.root = root
        self.path = root / "engine.sqlite3"
        self.db = None

    def _write(self, path, initial):
        with closing(sqlite3.connect(self.path, timeout=30)) as db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                PRAGMA synchronous=FULL;
                PRAGMA cache_size=-314573;
                PRAGMA temp_store=MEMORY;
            """)
            if initial:
                db.executescript("""
                    CREATE TABLE docs(id INTEGER PRIMARY KEY, url TEXT, title TEXT, body TEXT);
                    CREATE VIRTUAL TABLE fts USING fts5(
                        body,content='docs',content_rowid='id',
                        tokenize='unicode61 remove_diacritics 2');
                    CREATE TRIGGER index_body AFTER INSERT ON docs BEGIN
                        INSERT INTO fts(rowid,body) VALUES(new.id,new.body);
                    END;
                """)
            expected = db.execute("SELECT coalesce(max(id),0) FROM docs").fetchone()[0]
            batch = []
            with path.open(encoding="utf-8", newline="\n") as stream:
                for line in stream:
                    key, url, title, body = line.removesuffix("\n").split("\t")
                    expected += 1
                    if int(key) != expected or url != f"https://bench.example/{expected}":
                        raise ValueError("inconsistent document identity")
                    batch.append((expected, url, title, body))
                    if len(batch) == 512:
                        with db:
                            db.executemany("INSERT INTO docs VALUES(?,?,?,?)", batch)
                        batch.clear()
            with db:
                db.executemany("INSERT INTO docs VALUES(?,?,?,?)", batch)
                db.execute("INSERT INTO fts(fts) VALUES('optimize')")
            db.execute("VACUUM")
            db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()

    def build(self, path):
        self._write(path, True)
        self.cold_restart()

    def append(self, path):
        self._write(path, False)

    def cold_restart(self):
        self.close()
        self.db = sqlite3.connect(self.path.as_uri() + "?mode=ro", uri=True,
                                  check_same_thread=False, timeout=30)
        self.db.executescript("PRAGMA cache_size=-314573; PRAGMA mmap_size=128849018;")

    def count(self):
        return self.db.execute("SELECT count(*) FROM docs").fetchone()[0]

    def query(self, words, k):
        expr = " OR ".join('"' + word.replace('"', '""') + '"' for word in words)
        return [row[0] for row in self.db.execute(
            "SELECT rowid FROM fts WHERE fts MATCH ? ORDER BY rank LIMIT ?", (expr, k))]

    def get(self, id):
        return self.db.execute("SELECT url,title,body FROM docs WHERE id=?", (id,)).fetchone()

    def storage(self):
        return disk_usage(self.root, self.path)

    def close(self):
        if self.db is not None:
            self.db.close()
            self.db = None
