-- A downloaded subtitle belongs to its media file. The file is in the data folder
-- and external_path holds its name, which comes from its content.
ALTER TABLE file_streams
    ADD COLUMN downloaded_by uuid REFERENCES accounts(id) ON DELETE SET NULL,
    ADD COLUMN provider text,
    ADD COLUMN hearing_impaired boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT file_streams_download_check
        CHECK (source = 'download' OR (downloaded_by IS NULL AND provider IS NULL));

CREATE INDEX file_streams_downloaded_by ON file_streams (downloaded_by)
    WHERE downloaded_by IS NOT NULL;
CREATE INDEX file_streams_downloads ON file_streams (external_path)
    WHERE source = 'download';

-- Public services also give previews of the next episode.
ALTER TABLE file_segments
    DROP CONSTRAINT file_segments_kind_check,
    DROP CONSTRAINT file_segments_signature_check,
    DROP CONSTRAINT file_segments_online_check,
    ADD CONSTRAINT file_segments_kind_check
        CHECK (kind IN ('chapter', 'audiobook_chapter', 'intro', 'credits', 'recap', 'preview')),
    ADD CONSTRAINT file_segments_signature_check
        CHECK ((kind IN ('intro', 'credits', 'recap', 'preview')) = (detection_signature IS NOT NULL)),
    ADD CONSTRAINT file_segments_online_check
        CHECK (source = 'local' OR (kind IN ('intro', 'credits', 'recap', 'preview') AND ordinal = 1));
