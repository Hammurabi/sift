PRAGMA application_id=1397311060;
PRAGMA user_version=3;
CREATE TABLE IF NOT EXISTS limits(id INTEGER PRIMARY KEY, bytes INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS counters(id INTEGER PRIMARY KEY, evicted INTEGER NOT NULL);
INSERT OR IGNORE INTO counters VALUES (1,0);
CREATE TABLE IF NOT EXISTS blocked(url TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS docs(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    url TEXT NOT NULL UNIQUE,
    host TEXT NOT NULL,
    title TEXT NOT NULL,
    lang TEXT NOT NULL,
    tier TEXT NOT NULL CHECK (tier IN ('full','passage','compact')),
    timestamp INTEGER NOT NULL,
    quality REAL NOT NULL,
    body BLOB NOT NULL,
    digest BLOB NOT NULL UNIQUE,
    description TEXT NOT NULL,
    size INTEGER NOT NULL,
    utility REAL NOT NULL,
    signature BLOB
);
CREATE INDEX IF NOT EXISTS eviction ON docs(utility,timestamp);
CREATE INDEX IF NOT EXISTS by_time ON docs(timestamp DESC,id);
CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(
    body,title,url,content='',contentless_delete=1,
    tokenize='unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE IF NOT EXISTS vocab USING fts5vocab(fts,'row');
