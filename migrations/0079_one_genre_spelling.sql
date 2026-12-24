-- One genre has one spelling. Case, and a hyphen for a space, do not make
-- another genre: "Hip-Hop", "hip hop" and "Hip Hop" are one. Each is stored as
-- the name in `genres`, so no query folds text while it reads.
-- Taken at once and in the order writers take them, so a running import waits
-- instead of deadlocking with the rewrite below.
LOCK TABLE entities, entities_details IN SHARE ROW EXCLUSIVE MODE;

CREATE FUNCTION heya_genre_key(value text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN lower(regexp_replace(btrim(translate(value, '-', ' ')), '\s+', ' ', 'g'));

CREATE TABLE genres (
    key text PRIMARY KEY,
    name text NOT NULL
);

-- What a filter or a saved list calls a genre, as it is stored.
CREATE FUNCTION heya_genre(value text) RETURNS text
    LANGUAGE sql STABLE PARALLEL SAFE
    RETURN coalesce((SELECT g.name FROM genres g WHERE g.key = heya_genre_key(value)), value);

-- The most frequent spelling names the genre.
INSERT INTO genres(key, name)
    SELECT DISTINCT ON (heya_genre_key(value)) heya_genre_key(value), value
    FROM entities_details WHERE key = 'genre' AND octet_length(value) <= 2500
    GROUP BY value
    ORDER BY heya_genre_key(value), count(*) DESC, value;

-- An item that has two spellings keeps the first.
DELETE FROM entities_details d USING (
    SELECT entity_id, ordinal, row_number() OVER (
        PARTITION BY entity_id, heya_genre_key(value) ORDER BY ordinal) AS nth
    FROM entities_details WHERE key = 'genre' AND octet_length(value) <= 2500
) twice
WHERE d.entity_id = twice.entity_id AND d.key = 'genre' AND d.ordinal = twice.ordinal
  AND twice.nth > 1;

UPDATE entities_details d SET value = g.name FROM genres g
WHERE d.key = 'genre' AND octet_length(d.value) <= 2500
  AND g.key = heya_genre_key(d.value) AND d.value <> g.name;

-- Tags, documents and edits are all written through here.
CREATE FUNCTION genre_spelled() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF octet_length(NEW.value) > 2500 THEN
        RETURN NEW;
    END IF;
    INSERT INTO genres(key, name) VALUES (heya_genre_key(NEW.value), NEW.value)
        ON CONFLICT (key) DO NOTHING;
    NEW.value := heya_genre(NEW.value);
    -- The item has it already, further in front.
    IF EXISTS (SELECT FROM entities_details d WHERE d.entity_id = NEW.entity_id
               AND d.key = 'genre' AND d.value = NEW.value AND d.ordinal < NEW.ordinal) THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER genre_spelled BEFORE INSERT OR UPDATE ON entities_details
    FOR EACH ROW WHEN (NEW.key = 'genre') EXECUTE FUNCTION genre_spelled();
