-- What the passes over unmatched albums and the Credits page still have to
-- look at, and the credits of each item as the page counts them.

-- Albums that became unmatched, for the match by barcode.
CREATE TABLE barcode_due (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE
);

-- One row for each credit on an available album or track, as music_credits_page
-- reads them from music_contributors.
CREATE TABLE music_person_credits (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    n integer NOT NULL,
    album_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    role text NOT NULL,
    name text NOT NULL,
    folded text NOT NULL,
    mbid uuid,
    artist_id uuid,
    PRIMARY KEY (entity_id, n)
);
CREATE INDEX music_person_credits_album ON music_person_credits (album_id);
CREATE INDEX music_person_credits_name ON music_person_credits (folded);
CREATE INDEX music_person_credits_mbid ON music_person_credits (mbid) WHERE mbid IS NOT NULL;
CREATE INDEX music_person_credits_artist ON music_person_credits (artist_id)
    WHERE artist_id IS NOT NULL;

-- The same for the works of available tracks.
CREATE TABLE music_work_credits (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    n integer NOT NULL,
    album_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    mbid uuid,
    title text,
    folded text,
    movement text,
    number integer,
    PRIMARY KEY (entity_id, n)
);
CREATE INDEX music_work_credits_album ON music_work_credits (album_id);
CREATE INDEX music_work_credits_title ON music_work_credits (folded);
CREATE INDEX music_work_credits_mbid ON music_work_credits (mbid) WHERE mbid IS NOT NULL;

-- Items whose credits are to be read again.
CREATE TABLE music_credits_due (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE
);
-- Names and works to count again. They outlive the items that carried them, so
-- that a deleted item still takes its share off the page.
CREATE TABLE music_credit_names (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    work boolean NOT NULL,
    folded text,
    mbid uuid
);

CREATE INDEX music_role_people_key ON music_role_people (key);
CREATE INDEX music_work_titles_mbid ON music_work_titles (mbid) WHERE mbid IS NOT NULL;
CREATE INDEX music_work_titles_title ON music_work_titles (lower(title)) WHERE mbid IS NULL;

-- A round deletes the due rows that it reads. A writer updates a row that is
-- there already, so that the round waits for the writer and then sees its
-- change. All insert in one order, so that two never wait for each other.
CREATE FUNCTION barcode_due_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO barcode_due(entity_id)
    SELECT entity_id FROM changed
    WHERE kind = 'album' AND match_state IN ('needs_review','no_match')
      AND provider_entity_key IS NULL
    ORDER BY entity_id
    ON CONFLICT (entity_id) DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;
CREATE TRIGGER entity_metadata_barcode_added AFTER INSERT ON entity_metadata
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION barcode_due_note();
CREATE TRIGGER entity_metadata_barcode_changed AFTER UPDATE ON entity_metadata
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION barcode_due_note();

-- Credits and works, by the items in the transition table. An item that is
-- being deleted is left out; its stored rows go with it.
CREATE FUNCTION music_credits_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credits_due(entity_id)
    SELECT e.id FROM (SELECT DISTINCT entity_id FROM changed) c
    JOIN entities e ON e.id = c.entity_id
    ORDER BY e.id
    ON CONFLICT (entity_id) DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;
CREATE TRIGGER music_contributors_due_added AFTER INSERT ON music_contributors
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();
CREATE TRIGGER music_contributors_due_changed AFTER UPDATE ON music_contributors
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();
CREATE TRIGGER music_contributors_due_removed AFTER DELETE ON music_contributors
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();
CREATE TRIGGER music_works_due_added AFTER INSERT ON music_works
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();
CREATE TRIGGER music_works_due_changed AFTER UPDATE ON music_works
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();
CREATE TRIGGER music_works_due_removed AFTER DELETE ON music_works
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_note();

-- What can be played, and where it belongs. An album takes its tracks along.
CREATE FUNCTION music_credits_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credits_due(entity_id)
    WITH moved AS (
        SELECT n.id, n.kind FROM changed n JOIN previous o ON o.id = n.id
        WHERE n.kind IN ('artist','album','track')
          AND (o.available, o.parent_id, o.library_id)
              IS DISTINCT FROM (n.available, n.parent_id, n.library_id))
    SELECT id FROM (
        SELECT id FROM moved
        UNION
        SELECT t.id FROM moved m JOIN entities t ON t.parent_id = m.id AND t.kind = 'track'
        WHERE m.kind = 'album') items
    ORDER BY id
    ON CONFLICT (entity_id) DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_credits_moved AFTER UPDATE ON entities
    REFERENCING OLD TABLE AS previous NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_moved();

-- The ID of an artist decides whether a credit links to it.
CREATE FUNCTION music_credits_artist_id() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credits_due(entity_id)
    SELECT e.id FROM (SELECT DISTINCT entity_id FROM changed WHERE key = 'musicbrainz') c
    JOIN entities e ON e.id = c.entity_id AND e.kind = 'artist'
    ORDER BY e.id
    ON CONFLICT (entity_id) DO UPDATE SET entity_id = excluded.entity_id;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_details_credits_added AFTER INSERT ON entities_details
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_id();
CREATE TRIGGER entities_details_credits_changed AFTER UPDATE ON entities_details
    REFERENCING NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_id();
CREATE TRIGGER entities_details_credits_removed AFTER DELETE ON entities_details
    REFERENCING OLD TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION music_credits_artist_id();

-- However a stored row goes, its name is counted again.
CREATE FUNCTION music_person_credits_gone() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credit_names(work, folded, mbid)
    SELECT DISTINCT false, folded, mbid FROM removed;
    RETURN NULL;
END $$;
CREATE TRIGGER music_person_credits_removed AFTER DELETE ON music_person_credits
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION music_person_credits_gone();
CREATE FUNCTION music_work_credits_gone() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_credit_names(work, folded, mbid)
    SELECT DISTINCT true, folded, mbid FROM removed;
    RETURN NULL;
END $$;
CREATE TRIGGER music_work_credits_removed AFTER DELETE ON music_work_credits
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION music_work_credits_gone();

-- A removed library takes its credits off the page at once.
CREATE FUNCTION music_credits_library() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.removed_at IS NULL THEN
        INSERT INTO music_credits_due(entity_id)
        SELECT id FROM entities WHERE library_id = NEW.id AND kind IN ('album','track')
        ORDER BY id
        ON CONFLICT (entity_id) DO UPDATE SET entity_id = excluded.entity_id;
    ELSE
        DELETE FROM music_person_credits WHERE library_id = NEW.id;
        DELETE FROM music_work_credits WHERE library_id = NEW.id;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER libraries_credits_removed AFTER UPDATE OF removed_at ON libraries
    FOR EACH ROW WHEN ((OLD.removed_at IS NULL) <> (NEW.removed_at IS NULL))
    EXECUTE FUNCTION music_credits_library();
