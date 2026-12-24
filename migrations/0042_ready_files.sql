-- Files that can be analyzed, and files with sound, without reading the tables.
CREATE INDEX IF NOT EXISTS library_files_ready ON library_files (library_path_id,id)
    INCLUDE (library_id,content_stamp)
    WHERE class='primary' AND status='ok' AND NOT inspection_pending
        AND NOT rescan_needed AND NOT verification_needed;
CREATE INDEX IF NOT EXISTS file_streams_audio ON file_streams (file_id) WHERE kind='audio';
-- The size and state of a library's files, for the overview and storage pages.
CREATE INDEX IF NOT EXISTS library_files_sizes ON library_files (library_id)
    INCLUDE (size_bytes) WHERE status<>'missing';
-- Artists by their newest album.
CREATE INDEX IF NOT EXISTS entities_arrival ON entities (library_id,kind,parent_id,added_at)
    WHERE available AND kind='album';
