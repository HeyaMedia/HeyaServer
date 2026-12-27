-- Series of albums, such as "Dream Dance Vol. 1" to 95. A task finds them by the
-- names of the albums; triggers note the artists whose albums changed.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- A row stays when its last album goes, so that the ID is the same when the
-- albums come back. `artist_key` and `title_key` are the folded names that a
-- series was found by. One that only MusicBrainz names has none.
CREATE TABLE music_collections (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    title text NOT NULL,
    artist text,
    artist_key text,
    title_key text,
    musicbrainz_id uuid UNIQUE,
    CHECK ((artist_key IS NULL) = (title_key IS NULL)),
    UNIQUE (artist_key, title_key)
);

-- A place in a series. One without albums is a volume that is missing, which
-- only MusicBrainz can tell. Its record names a release group or a release.
CREATE TABLE music_collection_places (
    collection_id uuid NOT NULL REFERENCES music_collections(id) ON DELETE CASCADE,
    place integer NOT NULL,
    special boolean NOT NULL DEFAULT false,
    position integer,
    label text,
    title text,
    year integer,
    musicbrainz_id uuid,
    PRIMARY KEY (collection_id, place)
);

-- The albums of a place. Several are editions of one volume.
CREATE TABLE music_collection_albums (
    collection_id uuid NOT NULL,
    place integer NOT NULL,
    album_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    PRIMARY KEY (collection_id, album_id),
    FOREIGN KEY (collection_id, place)
        REFERENCES music_collection_places(collection_id, place) ON DELETE CASCADE
);
CREATE INDEX music_collection_albums_place ON music_collection_albums(collection_id, place);
CREATE INDEX music_collection_albums_album ON music_collection_albums(album_id);

-- An artist whose albums came, went or changed. One can be here many times: with
-- one row each, no writer waits for another.
CREATE TABLE music_collections_due (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    artist_id uuid NOT NULL
);

CREATE FUNCTION music_collections_album() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'DELETE' AND NEW.parent_id IS NOT NULL THEN
        INSERT INTO music_collections_due(artist_id) VALUES (NEW.parent_id);
    END IF;
    IF TG_OP <> 'INSERT' AND OLD.parent_id IS NOT NULL
        AND (TG_OP = 'DELETE' OR OLD.parent_id IS DISTINCT FROM NEW.parent_id) THEN
        INSERT INTO music_collections_due(artist_id) VALUES (OLD.parent_id);
    END IF;
    RETURN NULL;
END $$;
CREATE FUNCTION music_collections_artist() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO music_collections_due(artist_id) VALUES (NEW.id);
    RETURN NULL;
END $$;

CREATE TRIGGER music_collections_added AFTER INSERT ON entities
    FOR EACH ROW WHEN (NEW.kind = 'album') EXECUTE FUNCTION music_collections_album();
CREATE TRIGGER music_collections_removed AFTER DELETE ON entities
    FOR EACH ROW WHEN (OLD.kind = 'album') EXECUTE FUNCTION music_collections_album();
CREATE TRIGGER music_collections_changed
    AFTER UPDATE OF display_title, parent_id, available, year, release_date, min_age ON entities
    FOR EACH ROW WHEN (NEW.kind = 'album'
        AND (OLD.display_title, OLD.parent_id, OLD.available, OLD.year, OLD.release_date, OLD.min_age)
        IS DISTINCT FROM (NEW.display_title, NEW.parent_id, NEW.available, NEW.year, NEW.release_date, NEW.min_age))
    EXECUTE FUNCTION music_collections_album();
CREATE TRIGGER music_collections_renamed AFTER UPDATE OF title, display_title ON entities
    FOR EACH ROW WHEN (NEW.kind = 'artist'
        AND (OLD.title, OLD.display_title) IS DISTINCT FROM (NEW.title, NEW.display_title))
    EXECUTE FUNCTION music_collections_artist();

-- The task of the new server looks at all of them once.
INSERT INTO music_collections_due(artist_id)
    SELECT DISTINCT parent_id FROM entities WHERE kind = 'album' AND available;
