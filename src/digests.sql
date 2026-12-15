-- New stores only. The index narrows the probe, it never decides equality.
CREATE INDEX digest_candidates ON docs(substr(digest,1,8));
CREATE TRIGGER digest_insert BEFORE INSERT ON docs
WHEN EXISTS (SELECT 1 FROM docs WHERE substr(digest,1,8)=substr(NEW.digest,1,8)
             AND digest=NEW.digest)
BEGIN SELECT RAISE(ABORT,'duplicate document digest'); END;
CREATE TRIGGER digest_update BEFORE UPDATE OF digest ON docs
WHEN OLD.digest IS NOT NEW.digest AND EXISTS (
    SELECT 1 FROM docs WHERE substr(digest,1,8)=substr(NEW.digest,1,8)
    AND digest=NEW.digest AND id<>OLD.id)
BEGIN SELECT RAISE(ABORT,'duplicate document digest'); END;
