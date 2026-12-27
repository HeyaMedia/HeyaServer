-- How many episodes a season has, and when the newest one arrived. The newest
-- shows, Continue and the lists by watch state read every episode for it.
SET LOCAL lock_timeout = '15s';
CREATE TABLE season_counts (
    season_id uuid PRIMARY KEY REFERENCES entities (id) ON DELETE CASCADE,
    episodes integer NOT NULL DEFAULT 0,
    newest_at timestamptz
);

-- The first statement takes the rows, in order, so that two scans of a season
-- wait for each other. The second one then sees what the other one wrote.
CREATE FUNCTION season_counts_refresh(seasons uuid[]) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO season_counts AS c (season_id)
        SELECT id FROM entities WHERE id = ANY(seasons) AND kind = 'season' ORDER BY id
        ON CONFLICT (season_id) DO UPDATE SET episodes = c.episodes;
    UPDATE season_counts c SET episodes = n.episodes, newest_at = n.newest_at
        FROM unnest(seasons) AS s(id)
        CROSS JOIN LATERAL (SELECT count(*) AS episodes, max(e.added_at) AS newest_at
            FROM entities e WHERE e.parent_id = s.id AND e.kind = 'episode' AND e.available
            OFFSET 0) n
        WHERE c.season_id = s.id AND (c.episodes, c.newest_at) IS DISTINCT FROM (n.episodes, n.newest_at);
END $$;

CREATE FUNCTION season_counts_added() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE seasons uuid[];
BEGIN
    -- A season can come after its episodes.
    SELECT array_agg(DISTINCT CASE kind WHEN 'episode' THEN parent_id ELSE id END) INTO seasons
        FROM added WHERE kind IN ('season', 'episode');
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_season_added AFTER INSERT ON entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_added();

CREATE FUNCTION season_counts_removed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE seasons uuid[];
BEGIN
    SELECT array_agg(DISTINCT parent_id) INTO seasons FROM removed WHERE kind = 'episode';
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_season_removed AFTER DELETE ON entities
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_removed();

CREATE FUNCTION season_counts_changed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE seasons uuid[];
BEGIN
    SELECT array_agg(DISTINCT s.id) INTO seasons
        FROM previous o JOIN changed n USING (id)
        CROSS JOIN LATERAL (VALUES (o.parent_id, o.kind), (n.parent_id, n.kind)) AS s(id, kind)
        WHERE s.kind = 'episode'
          AND (o.parent_id, o.kind, o.available, o.added_at)
              IS DISTINCT FROM (n.parent_id, n.kind, n.available, n.added_at);
    IF seasons IS NOT NULL THEN PERFORM season_counts_refresh(seasons); END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_season_changed AFTER UPDATE ON entities
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION season_counts_changed();

-- The triggers lock out writers until this commits, so nothing is missed.
INSERT INTO season_counts (season_id, episodes, newest_at)
    SELECT s.id, count(e.id), max(e.added_at) FROM entities s
    LEFT JOIN entities e ON e.parent_id = s.id AND e.kind = 'episode' AND e.available
    WHERE s.kind = 'season' GROUP BY s.id;
ANALYZE season_counts;
