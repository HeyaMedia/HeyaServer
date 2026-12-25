-- Some download tools write a store's number in the form of a MusicBrainz ID:
-- each of the first four groups is one repeated digit. No real ID looks so.
-- The files keep their tags; only what was stored as an ID goes.
CREATE FUNCTION tag_mbid(value text) RETURNS uuid
LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE AS $$
-- Not an SQL function: the planner would try the cast of a value that is no
-- UUID before the check.
BEGIN
    IF pg_input_is_valid(value,'uuid') THEN
        IF value::uuid::text !~
            '^([0-9a-f])\1{7}-([0-9a-f])\2{3}-([0-9a-f])\3{3}-([0-9a-f])\4{3}-' THEN
            RETURN value::uuid;
        END IF;
    END IF;
    RETURN NULL;
END
$$;

-- A credit is not linked to an artist whose ID differs from its own, so these
-- songs and albums now show a link that was missing.
UPDATE entities SET changed_at=now() WHERE id IN (
    SELECT c.entity_id FROM music_contributors c
    WHERE c.artist_id IS NOT NULL AND c.musicbrainz_key IS NOT NULL
      AND EXISTS (SELECT FROM entities_details d WHERE d.entity_id=c.artist_id
          AND d.key='musicbrainz' AND lower(d.value)<>c.musicbrainz_key::text)
      AND (tag_mbid(c.musicbrainz_key::text) IS NULL
           OR NOT EXISTS (SELECT FROM entities_details d WHERE d.entity_id=c.artist_id
               AND d.key='musicbrainz' AND lower(d.value)<>c.musicbrainz_key::text
               AND tag_mbid(d.value) IS NOT NULL)));

UPDATE music_contributors SET musicbrainz_key=NULL
WHERE musicbrainz_key IS NOT NULL AND tag_mbid(musicbrainz_key::text) IS NULL;
UPDATE music_works SET musicbrainz_key=NULL
WHERE musicbrainz_key IS NOT NULL AND tag_mbid(musicbrainz_key::text) IS NULL;
DELETE FROM entities_details
WHERE key IN ('musicbrainz','musicbrainz_release')
  AND pg_input_is_valid(value,'uuid') AND tag_mbid(value) IS NULL;
