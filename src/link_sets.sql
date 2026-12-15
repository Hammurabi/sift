-- A reference is a 16-byte set identifier and a zero weight. Old edges
-- always have weight 1 or 4. Inline lists still have their original format.
CREATE TABLE IF NOT EXISTS link_sets(
  tag BLOB PRIMARY KEY CHECK(length(tag)=16),
  edges BLOB NOT NULL CHECK(length(edges) BETWEEN 68 AND 272 AND length(edges)%17=0),
  refs INTEGER NOT NULL DEFAULT 0 CHECK(refs>=0)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS link_sets_add AFTER INSERT ON ranks
WHEN length(new.links)=17 AND substr(new.links,17,1)=x'00'
BEGIN
  UPDATE link_sets SET refs=refs+1 WHERE tag=substr(new.links,1,16);
  SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'missing link set') END;
END;
CREATE TRIGGER IF NOT EXISTS link_sets_take AFTER UPDATE OF links ON ranks
WHEN new.links IS NOT old.links AND length(new.links)=17 AND substr(new.links,17,1)=x'00'
BEGIN
  UPDATE link_sets SET refs=refs+1 WHERE tag=substr(new.links,1,16);
  SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'missing link set') END;
END;
CREATE TRIGGER IF NOT EXISTS link_sets_release AFTER UPDATE OF links ON ranks
WHEN old.links IS NOT new.links AND length(old.links)=17 AND substr(old.links,17,1)=x'00'
BEGIN
  UPDATE link_sets SET refs=refs-1 WHERE tag=substr(old.links,1,16);
  DELETE FROM link_sets WHERE tag=substr(old.links,1,16) AND refs=0;
END;
CREATE TRIGGER IF NOT EXISTS link_sets_remove AFTER DELETE ON ranks
WHEN length(old.links)=17 AND substr(old.links,17,1)=x'00'
BEGIN
  UPDATE link_sets SET refs=refs-1 WHERE tag=substr(old.links,1,16);
  DELETE FROM link_sets WHERE tag=substr(old.links,1,16) AND refs=0;
END;
