-- The plays of each account summed by album. Shelves, "not lately", "more by"
-- and the counts each summed the whole history of an account at every page.
--
-- Playback only notes which album changed. The first read after a change sums
-- that album again, so writers never wait and a move needs no arithmetic.
CREATE TABLE account_album_plays (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    album_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    plays bigint NOT NULL,
    -- See play_taste.
    taste double precision NOT NULL,
    last_played_at timestamptz,
    PRIMARY KEY (account_id, album_id)
);
CREATE INDEX account_album_plays_album ON account_album_plays (album_id);

-- The albums to sum again. No key: two writers never meet on a row.
CREATE TABLE album_plays_due (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    album_id uuid NOT NULL
);
CREATE INDEX album_plays_due_account ON album_plays_due (account_id);

-- How much plays say about the taste of today: twice as much for each half year
-- later they were made. Counted from a fixed day, so no sum ages: two sums
-- compare the same way on any day.
CREATE FUNCTION play_taste(plays bigint, at timestamptz) RETURNS double precision
LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT plays * power(2::float8, (extract(epoch FROM at)::float8 - 1577836800) / 15552000)
$$;

CREATE FUNCTION album_plays_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        INSERT INTO album_plays_due(account_id, album_id)
            SELECT OLD.account_id, parent_id FROM entities
            WHERE id = OLD.entity_id AND kind = 'track' AND parent_id IS NOT NULL
              -- The account itself can be on its way out.
              AND EXISTS (SELECT FROM accounts WHERE id = OLD.account_id);
    END IF;
    IF TG_OP = 'INSERT' OR (TG_OP = 'UPDATE' AND NEW.entity_id <> OLD.entity_id) THEN
        INSERT INTO album_plays_due(account_id, album_id)
            SELECT NEW.account_id, parent_id FROM entities
            WHERE id = NEW.entity_id AND kind = 'track' AND parent_id IS NOT NULL;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER album_plays_added AFTER INSERT OR DELETE ON entity_progress
    FOR EACH ROW EXECUTE FUNCTION album_plays_note();
CREATE TRIGGER album_plays_changed AFTER UPDATE OF entity_id, play_count, last_played_at
    ON entity_progress FOR EACH ROW
    WHEN ((OLD.entity_id, OLD.play_count, OLD.last_played_at)
        IS DISTINCT FROM (NEW.entity_id, NEW.play_count, NEW.last_played_at))
    EXECUTE FUNCTION album_plays_note();

-- A song moves, hides, returns or goes: its album before and after.
CREATE FUNCTION album_plays_song() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO album_plays_due(account_id, album_id)
        SELECT p.account_id, a.id FROM entity_progress p
        CROSS JOIN (SELECT OLD.parent_id AS id
            UNION SELECT CASE WHEN TG_OP = 'UPDATE' THEN NEW.parent_id END) a
        WHERE p.entity_id = OLD.id AND a.id IS NOT NULL;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;
CREATE TRIGGER album_plays_song_gone BEFORE DELETE ON entities
    FOR EACH ROW WHEN (OLD.kind = 'track') EXECUTE FUNCTION album_plays_song();
CREATE TRIGGER album_plays_song_moved AFTER UPDATE OF available, parent_id, kind ON entities
    FOR EACH ROW WHEN ((OLD.kind = 'track' OR NEW.kind = 'track')
        AND (OLD.available, OLD.parent_id, OLD.kind)
            IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind))
    EXECUTE FUNCTION album_plays_song();

-- Sums what an account's marks name. A reader calls it before it reads.
CREATE FUNCTION album_plays_fold(account uuid) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    albums uuid[];
BEGIN
    IF NOT EXISTS (SELECT FROM album_plays_due WHERE account_id = account) THEN
        RETURN;
    END IF;
    -- Only folds of one account wait for each other.
    PERFORM pg_advisory_xact_lock(hashtextextended('album_plays ' || account, 0));
    -- Taking the marks and summing are two statements: the second sees every
    -- change whose mark the first took.
    WITH taken AS (
        DELETE FROM album_plays_due WHERE account_id = account RETURNING album_id
    ) SELECT array_agg(DISTINCT album_id) INTO albums FROM taken;
    -- An album that is being deleted is waited for and then left out, so that
    -- the reader gets no error. Locked before any row that goes with it.
    PERFORM FROM entities WHERE id = ANY(albums) ORDER BY id FOR KEY SHARE;
    DELETE FROM account_album_plays WHERE account_id = account AND album_id = ANY(albums);
    INSERT INTO account_album_plays(account_id, album_id, plays, taste, last_played_at)
        SELECT account, t.parent_id, sum(p.play_count),
            sum(play_taste(p.play_count, coalesce(p.last_played_at, p.updated_at))),
            max(p.last_played_at)
        FROM unnest(albums) AS due(id)
        JOIN entities t ON t.parent_id = due.id AND t.kind = 'track' AND t.available
        JOIN entity_progress p ON p.account_id = account AND p.entity_id = t.id
        GROUP BY t.parent_id
        HAVING sum(p.play_count) > 0 OR max(p.last_played_at) IS NOT NULL;
END $$;

-- The triggers above lock out writers until this commits, so nothing is missed.
INSERT INTO account_album_plays(account_id, album_id, plays, taste, last_played_at)
    SELECT p.account_id, t.parent_id, sum(p.play_count),
        sum(play_taste(p.play_count, coalesce(p.last_played_at, p.updated_at))),
        max(p.last_played_at)
    FROM entity_progress p
    JOIN entities t ON t.id = p.entity_id AND t.kind = 'track' AND t.available
        AND t.parent_id IS NOT NULL
    GROUP BY p.account_id, t.parent_id
    HAVING sum(p.play_count) > 0 OR max(p.last_played_at) IS NOT NULL;
ANALYZE account_album_plays;
