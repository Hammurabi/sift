-- Snapshot identity for RAM-only acceleration. A rollback restores the old
-- token, and a retried publication draws a new one even if IDs are reused.
CREATE TABLE IF NOT EXISTS sift_epoch(
    id INTEGER PRIMARY KEY CHECK(id=1), store BLOB NOT NULL CHECK(length(store)=16),
    score INTEGER NOT NULL, layout INTEGER NOT NULL
);
INSERT OR IGNORE INTO sift_epoch VALUES(1,randomblob(16),random(),random());
CREATE TRIGGER IF NOT EXISTS sift_doc_boost AFTER UPDATE OF quality,timestamp ON docs
WHEN old.quality<>new.quality OR old.timestamp<>new.timestamp BEGIN
    UPDATE sift_epoch SET score=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_rank_boost AFTER UPDATE OF seo,pagerank ON ranks
WHEN old.seo<>new.seo OR old.pagerank<>new.pagerank BEGIN
    UPDATE sift_epoch SET score=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_rank_removed AFTER DELETE ON ranks
WHEN EXISTS(SELECT 1 FROM docs WHERE id=old.id) BEGIN
    UPDATE sift_epoch SET score=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_segments_created AFTER INSERT ON packed_segments BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_segments_dropped AFTER DELETE ON packed_segments BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
