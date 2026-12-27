-- A ticket waits only for the removal of its library. A shared lock also waited
-- for every scan and analysis that was writing, until its commit was on the disk.
-- A file that changes meanwhile has another stamp, and opening the ticket then
-- finds that out, as for a ticket made just before the change.
CREATE OR REPLACE FUNCTION require_active_library() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    removed timestamptz;
    current_stamp text;
BEGIN
    -- These locks serialize new grants and tickets with library retirement.
    IF TG_TABLE_NAME = 'playback_sessions' THEN
        SELECT library.removed_at, file.content_stamp INTO removed, current_stamp
        FROM library_files AS file
        JOIN library_paths AS root ON root.id = file.library_path_id
        JOIN libraries AS library ON library.id = root.library_id
        WHERE file.id = NEW.file_id
        FOR KEY SHARE OF library, file;

        IF FOUND AND current_stamp IS DISTINCT FROM NEW.file_stamp THEN
            RAISE EXCEPTION 'ticket does not match the current file stamp' USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT removed_at INTO removed FROM libraries WHERE id = NEW.library_id FOR SHARE;
    END IF;

    IF removed IS NOT NULL THEN
        RAISE EXCEPTION 'library is being removed' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$$;
