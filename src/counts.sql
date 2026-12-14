-- Initialized once on writer open, including upgrades from early stores.
-- The WHERE guard prevents evaluating the count subqueries on later opens.
CREATE TABLE IF NOT EXISTS live_counts(
    id INTEGER PRIMARY KEY CHECK(id=1),
    n_full INTEGER NOT NULL CHECK(n_full>=0),
    n_passage INTEGER NOT NULL CHECK(n_passage>=0),
    n_compact INTEGER NOT NULL CHECK(n_compact>=0),
    n_blocked INTEGER NOT NULL CHECK(n_blocked>=0),
    n_queue INTEGER NOT NULL CHECK(n_queue>=0)
);
INSERT INTO live_counts
SELECT 1,
       (SELECT count(*) FROM docs WHERE tier='full'),
       (SELECT count(*) FROM docs WHERE tier='passage'),
       (SELECT count(*) FROM docs WHERE tier='compact'),
       (SELECT count(*) FROM blocked),
       (SELECT count(*) FROM skim_queue)
WHERE NOT EXISTS (SELECT 1 FROM live_counts WHERE id=1);

CREATE TRIGGER IF NOT EXISTS doc_added AFTER INSERT ON docs BEGIN
    UPDATE live_counts SET n_full=n_full+(new.tier='full'),
        n_passage=n_passage+(new.tier='passage'),
        n_compact=n_compact+(new.tier='compact') WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS doc_removed AFTER DELETE ON docs BEGIN
    UPDATE live_counts SET n_full=n_full-(old.tier='full'),
        n_passage=n_passage-(old.tier='passage'),
        n_compact=n_compact-(old.tier='compact') WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS tier_changed AFTER UPDATE OF tier ON docs BEGIN
    UPDATE live_counts SET n_full=n_full+(new.tier='full')-(old.tier='full'),
        n_passage=n_passage+(new.tier='passage')-(old.tier='passage'),
        n_compact=n_compact+(new.tier='compact')-(old.tier='compact') WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS url_blocked AFTER INSERT ON blocked BEGIN
    UPDATE live_counts SET n_blocked=n_blocked+1 WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS url_unblocked AFTER DELETE ON blocked BEGIN
    UPDATE live_counts SET n_blocked=n_blocked-1 WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS job_added AFTER INSERT ON skim_queue BEGIN
    UPDATE live_counts SET n_queue=n_queue+1 WHERE id=1;
END;
CREATE TRIGGER IF NOT EXISTS job_removed AFTER DELETE ON skim_queue BEGIN
    UPDATE live_counts SET n_queue=n_queue-1 WHERE id=1;
END;
