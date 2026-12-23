-- Albums of one record label, for the Music page.
CREATE INDEX IF NOT EXISTS library_files_details_label
    ON library_files_details (lower(btrim(value)), file_id)
    WHERE key IN ('probe_music_tag_label', 'probe_music_tag_publisher')
      AND ordinal = 0 AND octet_length(value) <= 1000;

-- Files set aside after a failed read. There are few of them.
CREATE INDEX IF NOT EXISTS library_files_rescan
    ON library_files (last_error)
    WHERE rescan_needed;
