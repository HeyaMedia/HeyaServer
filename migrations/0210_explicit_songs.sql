-- Explicit songs. An account with an age limit below 18 does not get them.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- Who says so: the record of the song at the metadata service, or its own name.
CREATE TABLE explicit_songs (
    entity_id uuid NOT NULL REFERENCES entities ON DELETE CASCADE,
    source    text NOT NULL CHECK (source IN ('record', 'name')),
    PRIMARY KEY (entity_id, source)
);

-- An album is closed when every song of it is.
CREATE FUNCTION set_album_ages(albums uuid[]) RETURNS void
LANGUAGE sql AS $$
    UPDATE public.entities a SET min_age = n.age
    FROM (SELECT b.id, (CASE WHEN count(t.id) > 0 AND bool_and(coalesce(t.min_age, 0) >= 18)
                             THEN 18 ELSE 0 END)::smallint AS age
          FROM public.entities b
          LEFT JOIN public.entities t ON t.parent_id = b.id AND t.kind = 'track'
          WHERE b.id = ANY(albums) AND b.kind = 'album' GROUP BY b.id) n
    WHERE a.id = n.id AND a.min_age IS DISTINCT FROM n.age
$$;

-- The only writer of the ages of songs. Of these songs, the marked ones are
-- explicit by this source, and the others are not.
CREATE FUNCTION set_explicit(songs uuid[], marked uuid[], who text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    albums uuid[];
BEGIN
    DELETE FROM explicit_songs x
    WHERE x.entity_id = ANY(songs) AND x.source = who AND NOT x.entity_id = ANY(marked);
    INSERT INTO explicit_songs(entity_id, source)
    SELECT e.id, who FROM public.entities e
    WHERE e.id = ANY(songs) AND e.id = ANY(marked) AND e.kind = 'track'
    ORDER BY e.id
    ON CONFLICT DO NOTHING;
    WITH wanted AS (
        SELECT e.id, (CASE WHEN EXISTS (SELECT FROM explicit_songs x WHERE x.entity_id = e.id)
                           THEN 18 ELSE 0 END)::smallint AS age
        FROM public.entities e WHERE e.id = ANY(songs) AND e.kind = 'track'
    ), changed AS (
        UPDATE public.entities e SET min_age = w.age FROM wanted w
        WHERE e.id = w.id AND e.min_age IS DISTINCT FROM w.age
        RETURNING e.parent_id
    )
    SELECT array_agg(DISTINCT parent_id) INTO albums FROM changed;
    IF albums IS NOT NULL THEN
        PERFORM set_album_ages(albums);
    END IF;
END $$;

-- As in 0067, but a song keeps its age when it moves, and so does an album.
CREATE OR REPLACE FUNCTION entity_age_on_write() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.kind IN ('season','episode') THEN
        -- Locked: a change of the show's age either waits for this row and then
        -- sees it, or is waited for and read.
        NEW.min_age := (SELECT min_age FROM entities WHERE id = NEW.parent_id FOR SHARE);
        IF TG_OP = 'UPDATE' AND NEW.kind = 'season' THEN
            UPDATE entities SET min_age = NEW.min_age
            WHERE parent_id = NEW.id AND kind = 'episode'
              AND min_age IS DISTINCT FROM NEW.min_age;
        END IF;
    ELSIF NEW.kind IN ('movie','series') THEN
        NEW.min_age := CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE title_age(NEW.id, NEW.kind) END;
    ELSIF TG_OP = 'INSERT' OR NEW.kind NOT IN ('track','album') OR OLD.kind <> NEW.kind THEN
        NEW.min_age := 0;
    END IF;
    RETURN NEW;
END $$;

-- An album that gets a song, or loses one to another album, is looked at again.
CREATE FUNCTION album_age_on_song() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        UPDATE public.entities SET min_age = 0 WHERE id = NEW.parent_id AND min_age = 18;
    ELSE
        PERFORM set_album_ages(ARRAY[OLD.parent_id, NEW.parent_id]);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_album_age_new AFTER INSERT ON entities
    FOR EACH ROW WHEN (NEW.kind = 'track' AND NEW.parent_id IS NOT NULL)
    EXECUTE FUNCTION album_age_on_song();
CREATE TRIGGER entities_album_age_moved AFTER UPDATE OF parent_id ON entities
    FOR EACH ROW WHEN (NEW.kind = 'track' AND OLD.parent_id IS DISTINCT FROM NEW.parent_id)
    EXECUTE FUNCTION album_age_on_song();

-- As in 0067, but it always asks the whole table: the connections of accounts
-- below 18 have a view of that name without explicit songs, and a file whose
-- song is not in it must stay closed.
CREATE OR REPLACE FUNCTION age_allows_file(account uuid, file uuid) RETURNS boolean
LANGUAGE plpgsql STABLE AS $$
DECLARE
    ceiling smallint := age_ceiling(account);
    unrated smallint := age_unrated(account);
    root uuid;
    folder text;
    main uuid;
    found boolean;
    open boolean;
BEGIN
    IF ceiling = 32767 THEN
        RETURN true;
    END IF;
    SELECT library_path_id, path, coalesce(primary_file_id, id) INTO root, folder, main
    FROM library_files WHERE id = file;
    SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
    INTO found, open
    FROM entity_files l JOIN public.entities e ON e.id = l.entity_id
    WHERE l.file_id IN (file, main);
    IF found THEN
        RETURN open;
    END IF;
    WHILE folder LIKE '%/%' LOOP
        folder := regexp_replace(folder, '/[^/]*$', '');
        SELECT count(*) > 0, coalesce(bool_and(coalesce(e.min_age, unrated) <= ceiling), true)
        INTO found, open
        FROM library_files f
        JOIN entity_files l ON l.file_id = f.id
        JOIN public.entities e ON e.id = l.entity_id
        WHERE f.library_path_id = root AND f.class = 'primary'
          AND f.path >= folder || '/' AND f.path < folder || '0';
        IF found THEN
            RETURN open;
        END IF;
    END LOOP;
    -- Nothing says what it belongs to.
    RETURN unrated = 0;
END $$;
