-- The record labels that the files of an album name. "More from <label>" read
-- them from the file tags, album by album, at each request.
CREATE TABLE album_labels (
    album_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    -- In small letters, without spaces around it.
    label text NOT NULL,
    -- As one of the files writes it.
    name text NOT NULL,
    -- The label the plays of the album count for: the label tag, else the
    -- publisher, of its first song that has one.
    main boolean NOT NULL,
    PRIMARY KEY (album_id, label)
);
CREATE INDEX album_labels_label ON album_labels (label);

-- The albums to read again, as album_plays_due.
CREATE TABLE album_labels_due (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    album_id uuid NOT NULL
);

CREATE VIEW album_label_tags AS
    SELECT t.parent_id AS album_id, lower(btrim(d.value)) AS label, btrim(d.value) AS name,
        d.key, t.id AS track_id
    FROM entities t
    JOIN entity_files s ON s.entity_id = t.id
    JOIN library_files_details d ON d.file_id = s.file_id AND d.ordinal = 0
        AND d.key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
        AND octet_length(d.value) <= 1000
    WHERE t.kind = 'track' AND t.available AND t.parent_id IS NOT NULL;

-- A label tag of a file is written or goes.
CREATE FUNCTION album_labels_tag() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO album_labels_due(album_id)
        SELECT DISTINCT t.parent_id FROM entity_files s
        JOIN entities t ON t.id = s.entity_id AND t.kind = 'track' AND t.parent_id IS NOT NULL
        WHERE s.file_id IN (
            CASE WHEN TG_OP <> 'INSERT' THEN OLD.file_id END,
            CASE WHEN TG_OP <> 'DELETE' THEN NEW.file_id END);
    RETURN NULL;
END $$;
CREATE TRIGGER album_labels_tag_added AFTER INSERT ON library_files_details
    FOR EACH ROW WHEN (NEW.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
    EXECUTE FUNCTION album_labels_tag();
CREATE TRIGGER album_labels_tag_gone AFTER DELETE ON library_files_details
    FOR EACH ROW WHEN (OLD.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
    EXECUTE FUNCTION album_labels_tag();
CREATE TRIGGER album_labels_tag_changed AFTER UPDATE ON library_files_details
    FOR EACH ROW WHEN ((OLD.key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
            OR NEW.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
        AND (OLD.file_id, OLD.key, OLD.ordinal, OLD.value)
            IS DISTINCT FROM (NEW.file_id, NEW.key, NEW.ordinal, NEW.value))
    EXECUTE FUNCTION album_labels_tag();

-- A file comes to or leaves a song. A new link matters only with a label tag.
-- One that goes always does: when the file is deleted, its tags are gone by the
-- time this runs.
CREATE FUNCTION album_labels_link() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO album_labels_due(album_id)
        SELECT t.parent_id FROM entities t
        WHERE t.id IN (
                CASE WHEN TG_OP <> 'INSERT' THEN OLD.entity_id END,
                CASE WHEN TG_OP <> 'DELETE' THEN NEW.entity_id END)
            AND t.kind = 'track' AND t.parent_id IS NOT NULL
            AND (TG_OP <> 'INSERT' OR EXISTS (SELECT FROM library_files_details d
                WHERE d.file_id = NEW.file_id
                    AND d.key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
                    AND d.ordinal = 0 AND octet_length(d.value) <= 1000));
    RETURN NULL;
END $$;
CREATE TRIGGER album_labels_linked AFTER INSERT OR DELETE ON entity_files
    FOR EACH ROW EXECUTE FUNCTION album_labels_link();
CREATE TRIGGER album_labels_relinked AFTER UPDATE OF entity_id, file_id ON entity_files
    FOR EACH ROW WHEN ((OLD.entity_id, OLD.file_id) IS DISTINCT FROM (NEW.entity_id, NEW.file_id))
    EXECUTE FUNCTION album_labels_link();

CREATE FUNCTION album_labels_song() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO album_labels_due(album_id)
        SELECT a.id FROM (SELECT OLD.parent_id AS id
            UNION SELECT CASE WHEN TG_OP = 'UPDATE' THEN NEW.parent_id END) a
        WHERE a.id IS NOT NULL;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;
CREATE TRIGGER album_labels_song_gone BEFORE DELETE ON entities
    FOR EACH ROW WHEN (OLD.kind = 'track') EXECUTE FUNCTION album_labels_song();
CREATE TRIGGER album_labels_song_moved AFTER UPDATE OF available, parent_id, kind ON entities
    FOR EACH ROW WHEN ((OLD.kind = 'track' OR NEW.kind = 'track')
        AND (OLD.available, OLD.parent_id, OLD.kind)
            IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind))
    EXECUTE FUNCTION album_labels_song();

CREATE FUNCTION album_labels_fold() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    albums uuid[];
BEGIN
    IF NOT EXISTS (SELECT FROM album_labels_due) THEN
        RETURN;
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended('album_labels', 0));
    WITH taken AS (DELETE FROM album_labels_due RETURNING album_id)
        SELECT array_agg(DISTINCT album_id) INTO albums FROM taken;
    -- An album that is being deleted is waited for and then left out, so that
    -- the reader gets no error. Locked before any row that goes with it.
    PERFORM FROM entities WHERE id = ANY(albums) ORDER BY id FOR KEY SHARE;
    DELETE FROM album_labels WHERE album_id = ANY(albums);
    INSERT INTO album_labels(album_id, label, name, main)
        SELECT tag.album_id, tag.label, tag.name,
            row_number() OVER (PARTITION BY tag.album_id ORDER BY tag.key, tag.track_id) = 1
        FROM unnest(albums) AS due(id)
        CROSS JOIN LATERAL (
            SELECT DISTINCT ON (v.label) v.* FROM album_label_tags v
            WHERE v.album_id = due.id AND v.label <> ''
            ORDER BY v.label, v.key, v.track_id
        ) tag;
END $$;

-- The triggers above lock out writers until this commits, so nothing is missed.
INSERT INTO album_labels(album_id, label, name, main)
    SELECT album_id, label, name,
        row_number() OVER (PARTITION BY album_id ORDER BY key, track_id) = 1
    FROM (SELECT DISTINCT ON (album_id, label) * FROM album_label_tags
        WHERE label <> '' ORDER BY album_id, label, key, track_id) tag;
ANALYZE album_labels;
