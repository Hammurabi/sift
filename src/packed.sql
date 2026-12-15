-- v4. All three stages of a rollover share one SQLite transaction.
-- Only the writable tail is stored in FTS5. Segment IDs are never reused.
CREATE VIRTUAL TABLE IF NOT EXISTS occurrences USING fts5vocab(fts,'instance');
CREATE TABLE IF NOT EXISTS packed_segments(
    seg INTEGER PRIMARY KEY AUTOINCREMENT, lo INTEGER NOT NULL, hi INTEGER NOT NULL,
    slots INTEGER NOT NULL, tokens INTEGER NOT NULL, blocks INTEGER NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0, CHECK(lo>0 AND lo<=hi AND slots BETWEEN 1 AND 65536)
);
CREATE INDEX IF NOT EXISTS packed_range ON packed_segments(hi);
CREATE TABLE IF NOT EXISTS packed_maps(
    seg INTEGER PRIMARY KEY REFERENCES packed_segments(seg) ON DELETE CASCADE,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS packed_blocks(
    seg INTEGER NOT NULL REFERENCES packed_segments(seg) ON DELETE CASCADE,
    last TEXT NOT NULL, data BLOB NOT NULL, PRIMARY KEY(seg,last)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packed_offsets(
    seg INTEGER NOT NULL REFERENCES packed_segments(seg) ON DELETE CASCADE,
    last TEXT NOT NULL, data BLOB NOT NULL, PRIMARY KEY(seg,last)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packed_dead(
    seg INTEGER NOT NULL REFERENCES packed_segments(seg) ON DELETE CASCADE,
    doc INTEGER NOT NULL, PRIMARY KEY(seg,doc)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packed_state(
    id INTEGER PRIMARY KEY CHECK(id=1), pending INTEGER NOT NULL CHECK(pending>=0),
    estimate INTEGER NOT NULL, stale INTEGER NOT NULL CHECK(stale>=0)
);
INSERT OR IGNORE INTO packed_state
    SELECT 1,n_full+n_passage+n_compact,0,0 FROM live_counts WHERE id=1;
CREATE TRIGGER IF NOT EXISTS packed_new AFTER INSERT ON docs BEGIN
    UPDATE packed_state SET pending=pending+1,estimate=estimate+new.size WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS packed_removed AFTER DELETE ON docs BEGIN
    INSERT INTO packed_dead(seg,doc)
      SELECT seg,old.id FROM packed_segments WHERE hi>=old.id AND lo<=old.id ORDER BY hi LIMIT 1;
    UPDATE packed_state SET pending=pending-(1-changes()),
      estimate=MAX(0,estimate-old.size*(1-changes())), stale=stale+changes() WHERE id=1;
END;

CREATE TABLE IF NOT EXISTS packed_shared(
    seg INTEGER PRIMARY KEY REFERENCES packed_segments(seg) ON DELETE CASCADE,
    chunks INTEGER NOT NULL, placements INTEGER NOT NULL, reused INTEGER NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS packed_cost(
    seg INTEGER PRIMARY KEY REFERENCES packed_segments(seg) ON DELETE CASCADE,
    filters INTEGER NOT NULL, shared INTEGER NOT NULL, chunks INTEGER NOT NULL,
    placements INTEGER NOT NULL, reused INTEGER NOT NULL
);
