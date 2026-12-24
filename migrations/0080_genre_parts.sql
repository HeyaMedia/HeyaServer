-- One value of a genre tag can hold several genres, or none. A new genre is no
-- longer added to `genres` by the trigger: two imports adding the same names in
-- another order could wait for each other. A task names what is new.

LOCK TABLE entities, entities_details IN SHARE ROW EXCLUSIVE MODE;

-- Compound names that stay whole: those that twenty items carry. What the
-- rule drops or splits is not a genre that is known.
DELETE FROM genres g WHERE g.name ~ '[;#|_]' OR length(g.name) > 40 AND g.name !~ '/'
    OR g.name ~ '^\d+$' OR g.name ~ '\d\d:\d\d'
    OR g.name ~* '(https?:|www\.|\.(com|net|org|info|de|ru)\M)'
    OR g.name ~ '/' AND (SELECT count(*) FROM entities_details d WHERE d.key = 'genre'
        AND d.value = g.name AND octet_length(d.value) <= 2500) < 20;
INSERT INTO genres(key, name)
    SELECT heya_genre_key(v), v FROM unnest(ARRAY[
        'pop/rock', 'contemporary pop/rock', 'alternative pop/rock', 'alternative/indie rock',
        'Rap/Hip Hop', 'Hip-Hop/Rap', 'R&B/Hip-Hop', 'R&B/Soul', 'funk / soul', 'Techno/House',
        'singer/songwriter', 'rock/pop', 'folk/world/country']) v
    ON CONFLICT (key) DO NOTHING;

CREATE FUNCTION heya_genre_parts(value text) RETURNS text[]
    LANGUAGE sql STABLE PARALLEL SAFE
    RETURN (
        WITH piece AS (
            -- ";", "#" and "|" always part two genres.
            SELECT btrim(p, E' \t\r\n"“”„«»') AS name, n
            FROM regexp_split_to_table(value, '[;#|]') WITH ORDINALITY x(p, n)
        ), under AS (
            -- "_" does when all of the parts, or all but one, are genres.
            SELECT btrim(s, E' \t\r\n"“”„«»') AS name, piece.n, m
            FROM piece CROSS JOIN LATERAL unnest(CASE
                WHEN strpos(piece.name, '_') > 0 AND (
                    SELECT count(g.key) > 0 AND count(*) - count(g.key) <= 1
                    FROM (SELECT DISTINCT heya_genre_key(u) AS key
                          FROM unnest(string_to_array(piece.name, '_')) u) asked
                    LEFT JOIN genres g ON g.key = asked.key
                    WHERE asked.key <> '')
                THEN string_to_array(piece.name, '_') ELSE ARRAY[piece.name] END)
                WITH ORDINALITY y(s, m)
        ), part AS (
            -- "/" does too, unless the whole is a genre: "funk / soul".
            SELECT btrim(s, E' \t\r\n"“”„«»') AS name, under.n, under.m, o
            FROM under CROSS JOIN LATERAL unnest(CASE
                WHEN under.name ~* '(https?:|www\.)' OR under.name ~ '\d\d:\d\d'
                  OR EXISTS (SELECT FROM genres g WHERE g.key = heya_genre_key(under.name))
                THEN ARRAY[under.name] ELSE string_to_array(under.name, '/') END)
                WITH ORDINALITY y(s, o)
        ), kept AS (
            -- No times of lyrics, long sentences, bare numbers or addresses.
            SELECT DISTINCT ON (heya_genre_key(name)) name, n, m, o FROM part
            WHERE heya_genre_key(name) <> '' AND name !~ '^\d+$' AND name !~ '\d\d:\d\d'
              AND name !~* '(https?:|www\.|\.(com|net|org|info|de|ru)\M)'
              AND (length(name) <= 40
                   OR EXISTS (SELECT FROM genres g WHERE g.key = heya_genre_key(name)))
            ORDER BY heya_genre_key(name), n, m, o
        )
        SELECT coalesce((SELECT array_agg(name ORDER BY n, m, o) FROM
            (SELECT * FROM kept ORDER BY n, m, o LIMIT 20) first), '{}')
    );

-- Tags, documents and edits are all written through here. A value that holds
-- several genres becomes several rows, 200 ordinals apart, which keeps each
-- within the range of what wrote it.
CREATE OR REPLACE FUNCTION genre_spelled() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parts text[];
BEGIN
    IF octet_length(NEW.value) > 2500 THEN
        RETURN NEW;
    END IF;
    -- An upsert comes here again with the value that the insert step made.
    IF TG_OP = 'UPDATE' OR pg_trigger_depth() > 1 THEN
        NEW.value := heya_genre(NEW.value);
    ELSE
        parts := heya_genre_parts(NEW.value);
        -- What an earlier value of this row added.
        DELETE FROM entities_details WHERE entity_id = NEW.entity_id AND key = 'genre'
            AND ordinal = ANY (ARRAY(SELECT NEW.ordinal + 200 * k FROM generate_series(1, 19) k));
        IF cardinality(parts) = 0 THEN
            -- A tag that no longer names a genre takes its row along.
            DELETE FROM entities_details
                WHERE entity_id = NEW.entity_id AND key = 'genre' AND ordinal = NEW.ordinal
                  AND NEW.ordinal < 5000;
            RETURN NULL;
        END IF;
        NEW.value := heya_genre(parts[1]);
        INSERT INTO entities_details(entity_id, key, ordinal, value)
            SELECT NEW.entity_id, 'genre', NEW.ordinal + 200 * (n - 1)::int, part
            FROM unnest(parts) WITH ORDINALITY x(part, n) WHERE n > 1
            ON CONFLICT (entity_id, key, ordinal) DO UPDATE SET value = excluded.value;
    END IF;
    -- The item has it already, further in front.
    IF EXISTS (SELECT FROM entities_details d WHERE d.entity_id = NEW.entity_id
               AND d.key = 'genre' AND d.value = NEW.value AND d.ordinal < NEW.ordinal) THEN
        RETURN CASE WHEN TG_OP = 'INSERT' THEN NULL ELSE NEW END;
    END IF;
    RETURN NEW;
END $$;

-- What is stored already goes through the rule: taken out and written again.
CREATE TEMP TABLE genre_junk ON COMMIT DROP AS
    SELECT value FROM entities_details WHERE key = 'genre' AND octet_length(value) <= 2500
    GROUP BY value HAVING heya_genre_parts(value) <> ARRAY[value];
CREATE TEMP TABLE genre_again (entity_id uuid, ordinal int, value text) ON COMMIT DROP;
WITH gone AS (
    DELETE FROM entities_details d USING genre_junk j
    WHERE d.key = 'genre' AND d.value = j.value AND octet_length(d.value) <= 2500
    RETURNING d.entity_id, d.ordinal, d.value)
INSERT INTO genre_again SELECT * FROM gone;
INSERT INTO entities_details(entity_id, key, ordinal, value)
    SELECT entity_id, 'genre', ordinal, value FROM genre_again ORDER BY entity_id, ordinal
    ON CONFLICT (entity_id, key, ordinal) DO NOTHING;
