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

-- Normal publication writes maps and blocks while blocks=0, and drops
-- them by cascade after removing the parent. Direct repairs of a sealed
-- run also need to retire every decoded copy, including the mapped file.
CREATE TRIGGER IF NOT EXISTS sift_sealed_update AFTER UPDATE ON packed_segments BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_map_update AFTER UPDATE ON packed_maps BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_map_insert AFTER INSERT ON packed_maps
WHEN EXISTS(SELECT 1 FROM packed_segments WHERE seg=new.seg AND blocks>0) BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_map_delete AFTER DELETE ON packed_maps
WHEN EXISTS(SELECT 1 FROM packed_segments WHERE seg=old.seg) BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_block_update AFTER UPDATE ON packed_blocks BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_block_insert AFTER INSERT ON packed_blocks
WHEN EXISTS(SELECT 1 FROM packed_segments WHERE seg=new.seg AND blocks>0) BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_block_delete AFTER DELETE ON packed_blocks
WHEN EXISTS(SELECT 1 FROM packed_segments WHERE seg=old.seg) BEGIN
    UPDATE sift_epoch SET layout=random() WHERE id=1;
END;

-- Keep queue-only commits and service heartbeats out of search caches.
-- Corpus also covers packed layout changes, since a seal retires FTS rows.
CREATE TABLE IF NOT EXISTS sift_mutation(
    id INTEGER PRIMARY KEY CHECK(id=1), corpus INTEGER NOT NULL, visible INTEGER NOT NULL
);
INSERT OR IGNORE INTO sift_mutation VALUES(1,random(),random());
CREATE TRIGGER IF NOT EXISTS sift_revision_docs_insert AFTER INSERT ON docs
BEGIN
    UPDATE sift_mutation SET corpus=random(), visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_docs_delete AFTER DELETE ON docs
BEGIN
    UPDATE sift_mutation SET corpus=random(), visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_docs_update AFTER UPDATE ON docs
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_ranks_insert AFTER INSERT ON ranks
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_ranks_delete AFTER DELETE ON ranks
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_ranks_update AFTER UPDATE OF seo,pagerank ON ranks
WHEN old.seo<>new.seo OR old.pagerank<>new.pagerank BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_packed_segments_insert AFTER INSERT ON packed_segments
BEGIN
    UPDATE sift_mutation SET corpus=random(), visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_packed_segments_delete AFTER DELETE ON packed_segments
BEGIN
    UPDATE sift_mutation SET corpus=random(), visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_vector_codes_insert AFTER INSERT ON vector_codes
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_vector_codes_delete AFTER DELETE ON vector_codes
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS sift_revision_vector_codes_update AFTER UPDATE ON vector_codes
BEGIN
    UPDATE sift_mutation SET visible=random() WHERE id=1;
END;

-- A pending seed must not outlive an explicit removal request.
CREATE TABLE IF NOT EXISTS site_seeds(
    id INTEGER PRIMARY KEY, key BLOB UNIQUE NOT NULL, url TEXT
);
CREATE INDEX IF NOT EXISTS waiting_seeds ON site_seeds(id) WHERE url IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS seed_withdraw AFTER INSERT ON blocked BEGIN
    UPDATE site_seeds SET url=NULL WHERE url IS NOT NULL AND url=new.url;
END;
