-- The content stamp at which local skip marker detection last read a file.
ALTER TABLE library_files ADD COLUMN markers_detected_stamp text;
CREATE INDEX library_files_markers_pending ON library_files (library_id)
    WHERE class = 'primary' AND status = 'ok'
      AND markers_detected_stamp IS DISTINCT FROM content_stamp;

-- Work windows replace work hours. Resume the queues that work hours paused.
-- River creates its tables after this migration on an empty database.
DO $migration$
BEGIN
    IF to_regclass('river_queue') IS NOT NULL THEN
        UPDATE river_queue SET paused_at = NULL, updated_at = now()
        WHERE name = ANY (string_to_array(
            (SELECT value FROM config WHERE account_id IS NULL AND key = 'work_hours_held'), ','));
    END IF;
END
$migration$;
DELETE FROM config WHERE account_id IS NULL AND key LIKE 'work\_hours\_%';
