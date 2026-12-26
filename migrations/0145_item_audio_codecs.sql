-- The audio codecs of each song, album and artist, for the filter of the music
-- lists. Asking the files of a few hundred thousand songs takes seconds. The
-- catalog writes them in the same step as `entities.lossless`, from the same files.

-- The name of a codec in filters: all plain PCM is one.
CREATE FUNCTION heya_audio_codec(codec text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN codec LIKE 'pcm%' THEN 'pcm' ELSE codec END;

CREATE TABLE item_audio_codecs (
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    codec text NOT NULL,
    PRIMARY KEY (entity_id, codec)
);

WITH songs AS MATERIALIZED (
    SELECT DISTINCT e.id, e.parent_id, e.available, heya_audio_codec(s.codec) AS codec
    FROM entities e
    JOIN entity_files ef ON ef.entity_id = e.id
    JOIN library_files f ON f.id = ef.file_id AND f.status = 'ok' AND f.class = 'primary'
    JOIN file_streams s ON s.file_id = f.id AND s.kind = 'audio' AND s.codec IS NOT NULL
    WHERE e.kind = 'track'
), albums AS MATERIALIZED (
    SELECT DISTINCT a.id, a.parent_id, a.available, s.codec
    FROM songs s JOIN entities a ON a.id = s.parent_id AND a.kind = 'album'
    WHERE s.available
), artists AS (
    SELECT p.id, a.codec FROM albums a JOIN entities p ON p.id = a.parent_id AND p.kind = 'artist'
    WHERE a.available
    UNION
    SELECT cr.artist_id, s.codec FROM music_credits cr JOIN songs s ON s.id = cr.entity_id
    WHERE s.available
)
INSERT INTO item_audio_codecs(entity_id, codec)
    SELECT id, codec FROM songs
    UNION ALL SELECT id, codec FROM albums
    UNION ALL SELECT id, codec FROM artists;

CREATE INDEX item_audio_codecs_items ON item_audio_codecs (codec, entity_id);
ANALYZE item_audio_codecs;
