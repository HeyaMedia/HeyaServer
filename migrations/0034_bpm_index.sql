-- Songs with a tagged tempo, for the tempo list.
CREATE INDEX IF NOT EXISTS library_files_details_bpm
    ON library_files_details (file_id)
    WHERE key = 'probe_music_tag_bpm' AND ordinal = 0;
