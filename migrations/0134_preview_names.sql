-- The cache name of the preview pictures of each video file, so that the
-- previews page counts without planning every file. `name` is null when
-- playback cannot plan the file.
CREATE TABLE preview_names (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    stamp text NOT NULL,
    format text NOT NULL,
    name text
);

-- Video files whose name has to be worked out. `changes` rises when a file
-- changes again before it was named.
CREATE TABLE preview_names_due (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    changes integer NOT NULL DEFAULT 0
);

CREATE FUNCTION mark_preview_name_due() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO preview_names_due(file_id)
    SELECT NEW.id FROM libraries WHERE id=NEW.library_id AND kind IN ('movies','tv','anime')
    ON CONFLICT (file_id) DO UPDATE SET changes=preview_names_due.changes+1;
    RETURN NULL;
END;
$$;

CREATE TRIGGER library_files_preview_name_new
    AFTER INSERT ON library_files
    FOR EACH ROW WHEN (NEW.probed_at IS NOT NULL)
    EXECUTE FUNCTION mark_preview_name_due();

CREATE TRIGGER library_files_preview_name_changed
    AFTER UPDATE OF probed_at, content_stamp, duration_ms, path, container ON library_files
    FOR EACH ROW WHEN (NEW.probed_at IS NOT NULL AND
        (OLD.probed_at, OLD.content_stamp, OLD.duration_ms, OLD.path, OLD.container)
        IS DISTINCT FROM
        (NEW.probed_at, NEW.content_stamp, NEW.duration_ms, NEW.path, NEW.container))
    EXECUTE FUNCTION mark_preview_name_due();

INSERT INTO preview_names_due(file_id)
SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
WHERE l.removed_at IS NULL AND l.kind IN ('movies','tv','anime') AND f.class='primary'
  AND f.probed_at IS NOT NULL
  AND EXISTS (SELECT FROM file_streams s WHERE s.file_id=f.id AND s.source='embedded'
        AND s.kind='video');
