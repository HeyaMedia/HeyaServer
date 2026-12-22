-- Intro, credits and recap markers from public services sit beside local detection.
ALTER TABLE file_segments
    ADD COLUMN source text NOT NULL DEFAULT 'local'
        CHECK (source IN ('local', 'theintrodb', 'skipmedb', 'aniskip')),
    DROP CONSTRAINT file_segments_kind_check,
    DROP CONSTRAINT file_segments_check1,
    ADD CONSTRAINT file_segments_kind_check
        CHECK (kind IN ('chapter', 'audiobook_chapter', 'intro', 'credits', 'recap')),
    ADD CONSTRAINT file_segments_signature_check
        CHECK ((kind IN ('intro', 'credits', 'recap')) = (detection_signature IS NOT NULL)),
    -- Local rows use ordinal 0 per kind and online rows ordinal 1, so
    -- (file_id, kind, ordinal) stays unique and chapter upserts keep their key.
    ADD CONSTRAINT file_segments_online_check
        CHECK (source = 'local' OR (kind IN ('intro', 'credits', 'recap') AND ordinal = 1));

ALTER TABLE library_files
    ADD COLUMN markers_checked_at timestamptz,
    ADD COLUMN markers_check_failed boolean NOT NULL DEFAULT false;

-- A replaced file has not been checked.
CREATE FUNCTION forget_marker_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.markers_checked_at := NULL;
    NEW.markers_check_failed := false;
    RETURN NEW;
END $$;

CREATE TRIGGER library_files_forget_marker_check
    BEFORE UPDATE OF content_stamp ON library_files
    FOR EACH ROW WHEN (OLD.content_stamp IS DISTINCT FROM NEW.content_stamp)
    EXECUTE FUNCTION forget_marker_check();
