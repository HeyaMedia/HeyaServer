-- The whole BPM of a file's tags, in a table of its own so that the tempo
-- counts start from the files that have one. Placeholders such as 0 get no row.
SET LOCAL lock_timeout = '15s';
-- Writers wait, readers never do. Both at once and in the order a scan writes,
-- or a scan could hold one and wait for the other.
LOCK TABLE library_files, library_files_details IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE file_tempo (
    file_id uuid PRIMARY KEY,
    bpm smallint NOT NULL CHECK (bpm BETWEEN 30 AND 300)
);

CREATE FUNCTION tag_bpm(value text) RETURNS smallint LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN value ~ '^ *[0-9]{1,3}([.][0-9]+)? *$' THEN
        CASE WHEN round(value::numeric) BETWEEN 30 AND 300 THEN round(value::numeric)::smallint END
    END
$$;

CREATE FUNCTION file_tempo_follows_tags() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.key = 'probe_music_tag_bpm' AND OLD.ordinal = 0 THEN
        DELETE FROM file_tempo WHERE file_id = OLD.file_id;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.key = 'probe_music_tag_bpm' AND NEW.ordinal = 0
       AND tag_bpm(NEW.value) IS NOT NULL THEN
        INSERT INTO file_tempo(file_id, bpm) VALUES (NEW.file_id, tag_bpm(NEW.value))
        ON CONFLICT (file_id) DO UPDATE SET bpm = excluded.bpm;
    END IF;
    RETURN NULL;
END $$;

CREATE TRIGGER library_files_details_bpm_added AFTER INSERT ON library_files_details
    FOR EACH ROW WHEN (NEW.key = 'probe_music_tag_bpm') EXECUTE FUNCTION file_tempo_follows_tags();
CREATE TRIGGER library_files_details_bpm_changed AFTER UPDATE ON library_files_details
    FOR EACH ROW WHEN (NEW.key = 'probe_music_tag_bpm' OR OLD.key = 'probe_music_tag_bpm')
    EXECUTE FUNCTION file_tempo_follows_tags();
CREATE TRIGGER library_files_details_bpm_removed AFTER DELETE ON library_files_details
    FOR EACH ROW WHEN (OLD.key = 'probe_music_tag_bpm') EXECUTE FUNCTION file_tempo_follows_tags();

-- The condition on the length lets the old tempo index serve this read.
INSERT INTO file_tempo(file_id, bpm)
SELECT file_id, tag_bpm(value) FROM library_files_details
WHERE key = 'probe_music_tag_bpm' AND ordinal = 0 AND octet_length(value) <= 64
  AND tag_bpm(value) IS NOT NULL
ON CONFLICT (file_id) DO NOTHING;

ALTER TABLE file_tempo ADD FOREIGN KEY (file_id) REFERENCES library_files ON DELETE CASCADE;
ANALYZE file_tempo;
