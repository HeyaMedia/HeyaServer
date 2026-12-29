-- 2A. Files, measurements and inventory.

CREATE FUNCTION heya_server.library_sizes_added() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO library_deltas(measure, library_id, files, bytes)
        SELECT 'files', library_id, count(*), coalesce(sum(size_bytes), 0) FROM added
        WHERE status <> 'missing' GROUP BY library_id;
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.library_sizes_removed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO library_deltas(measure, library_id, files, bytes)
        SELECT 'files', library_id, -count(*), -coalesce(sum(size_bytes), 0) FROM removed
        -- The library itself can be on its way out.
        WHERE status <> 'missing' AND library_id IN (SELECT id FROM libraries)
        GROUP BY library_id;
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.library_sizes_changed() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO library_deltas(measure, library_id, files, bytes)
        SELECT 'files', library_id, sum(files), sum(bytes) FROM (
            SELECT library_id, 1 AS files, size_bytes AS bytes FROM added
                WHERE status <> 'missing'
            UNION ALL
            SELECT library_id, -1, -size_bytes FROM removed WHERE status <> 'missing'
        ) change GROUP BY library_id
        HAVING sum(files) <> 0 OR sum(bytes) <> 0;
    RETURN NULL;
END $$;
CREATE TRIGGER library_files_sized AFTER INSERT ON heya_server.library_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_added();
CREATE TRIGGER library_files_unsized AFTER DELETE ON heya_server.library_files
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_removed();
CREATE TRIGGER library_files_resized AFTER UPDATE ON heya_server.library_files
    REFERENCING OLD TABLE AS removed NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_changed();

CREATE FUNCTION heya_server.library_files_untitled_new() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, file_id)
        SELECT 'untitled', id FROM added WHERE class = 'primary' ORDER BY id
        ON CONFLICT (file_id) WHERE queue='untitled' DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.library_files_untitled_class() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, file_id) VALUES ('untitled', NEW.id) ON CONFLICT (file_id) WHERE queue='untitled' DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.library_files_untitled_linked() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    DELETE FROM work u USING added a WHERE u.queue='untitled' AND u.file_id = a.file_id;
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.library_files_untitled_again() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    -- The file itself can be on its way out, and another title can still have it.
    INSERT INTO work(queue, file_id)
        SELECT DISTINCT 'untitled', f.id FROM removed r JOIN library_files f ON f.id = r.file_id
        WHERE f.class = 'primary' ORDER BY f.id
        ON CONFLICT (file_id) WHERE queue='untitled' DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER library_files_untitled_new AFTER INSERT ON heya_server.library_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_new();
-- A probe changes neither, so it only pays for this comparison.
CREATE TRIGGER library_files_untitled_class AFTER UPDATE OF class ON heya_server.library_files
    FOR EACH ROW WHEN (NEW.class = 'primary' AND OLD.class IS DISTINCT FROM NEW.class)
    EXECUTE FUNCTION library_files_untitled_class();
CREATE TRIGGER entity_files_titled AFTER INSERT ON heya_server.entity_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_linked();
CREATE TRIGGER entity_files_untitled AFTER DELETE ON heya_server.entity_files
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_again();

CREATE FUNCTION heya_server.mark_preview_name_due() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, file_id, changes)
    SELECT 'previews', NEW.id, 0 FROM libraries WHERE id=NEW.library_id AND kind IN ('movies','tv','anime')
    ON CONFLICT (file_id) WHERE queue='previews' DO UPDATE SET changes=work.changes+1;
    RETURN NULL;
END;
$$;

CREATE TRIGGER library_files_preview_name_new
    AFTER INSERT ON heya_server.library_files
    FOR EACH ROW WHEN (NEW.probed_at IS NOT NULL)
    EXECUTE FUNCTION mark_preview_name_due();

CREATE TRIGGER library_files_preview_name_changed
    AFTER UPDATE OF probed_at, content_stamp, duration_ms, path, container ON heya_server.library_files
    FOR EACH ROW WHEN (NEW.probed_at IS NOT NULL AND
        (OLD.probed_at, OLD.content_stamp, OLD.duration_ms, OLD.path, OLD.container)
        IS DISTINCT FROM
        (NEW.probed_at, NEW.content_stamp, NEW.duration_ms, NEW.path, NEW.container))
    EXECUTE FUNCTION mark_preview_name_due();

CREATE FUNCTION heya_server.title_streams_files() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, changed_id)
        SELECT DISTINCT 'streams', e.id FROM changed c
        JOIN entity_files ef ON ef.file_id = c.file_id
        JOIN entities e ON e.id = ef.entity_id
        WHERE e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.title_streams_links() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, changed_id)
        SELECT DISTINCT 'streams', e.id FROM changed c JOIN entities e ON e.id = c.entity_id
        WHERE e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;
CREATE FUNCTION heya_server.title_streams_status() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, changed_id)
        SELECT 'streams', e.id FROM entity_files ef JOIN entities e ON e.id = ef.entity_id
        WHERE ef.file_id = NEW.id AND e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;

CREATE TRIGGER title_streams_file_status AFTER UPDATE OF status ON heya_server.library_files
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status) EXECUTE FUNCTION title_streams_status();

CREATE TRIGGER title_streams_linked AFTER INSERT ON heya_server.entity_files
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_linked_again AFTER UPDATE ON heya_server.entity_files
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_linked_before AFTER UPDATE ON heya_server.entity_files
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_unlinked AFTER DELETE ON heya_server.entity_files
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();

CREATE TRIGGER title_streams_probed AFTER INSERT ON heya_server.file_streams
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();
CREATE TRIGGER title_streams_probed_again AFTER UPDATE ON heya_server.file_streams
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();
CREATE TRIGGER title_streams_forgotten AFTER DELETE ON heya_server.file_streams
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();

CREATE FUNCTION heya_server.album_labels_tag() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, album_id)
        SELECT DISTINCT 'labels', t.parent_id FROM entity_files s
        JOIN entities t ON t.id = s.entity_id AND t.kind = 'track' AND t.parent_id IS NOT NULL
        WHERE s.file_id IN (
            CASE WHEN TG_OP <> 'INSERT' THEN OLD.file_id END,
            CASE WHEN TG_OP <> 'DELETE' THEN NEW.file_id END);
    RETURN NULL;
END $$;
CREATE TRIGGER album_labels_tag_added AFTER INSERT ON heya_server.file_details
    FOR EACH ROW WHEN (NEW.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
    EXECUTE FUNCTION album_labels_tag();
CREATE TRIGGER album_labels_tag_gone AFTER DELETE ON heya_server.file_details
    FOR EACH ROW WHEN (OLD.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
    EXECUTE FUNCTION album_labels_tag();
CREATE TRIGGER album_labels_tag_changed AFTER UPDATE ON heya_server.file_details
    FOR EACH ROW WHEN ((OLD.key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
            OR NEW.key IN ('probe_music_tag_label', 'probe_music_tag_publisher'))
        AND (OLD.file_id, OLD.key, OLD.ordinal, OLD.value)
            IS DISTINCT FROM (NEW.file_id, NEW.key, NEW.ordinal, NEW.value))
    EXECUTE FUNCTION album_labels_tag();

-- A file comes to or leaves a song. A new link matters only with a label tag.
-- One that goes always does: when the file is deleted, its tags are gone by the
-- time this runs.
CREATE FUNCTION heya_server.album_labels_link() RETURNS trigger LANGUAGE plpgsql
SET search_path = heya_server, pg_temp AS $$
BEGIN
    INSERT INTO work(queue, album_id)
        SELECT 'labels', t.parent_id FROM entities t
        WHERE t.id IN (
                CASE WHEN TG_OP <> 'INSERT' THEN OLD.entity_id END,
                CASE WHEN TG_OP <> 'DELETE' THEN NEW.entity_id END)
            AND t.kind = 'track' AND t.parent_id IS NOT NULL
            AND (TG_OP <> 'INSERT' OR EXISTS (SELECT FROM file_details d
                WHERE d.file_id = NEW.file_id
                    AND d.key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
                    AND d.ordinal = 0 AND octet_length(d.value) <= 1000));
    RETURN NULL;
END $$;
CREATE TRIGGER album_labels_linked AFTER INSERT OR DELETE ON heya_server.entity_files
    FOR EACH ROW EXECUTE FUNCTION album_labels_link();
CREATE TRIGGER album_labels_relinked AFTER UPDATE OF entity_id, file_id ON heya_server.entity_files
    FOR EACH ROW WHEN ((OLD.entity_id, OLD.file_id) IS DISTINCT FROM (NEW.entity_id, NEW.file_id))
    EXECUTE FUNCTION album_labels_link();
