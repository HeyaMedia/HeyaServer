-- Files that share an album artist name are looked up for every published
-- folder, while the library is locked.
CREATE INDEX IF NOT EXISTS library_files_details_album_artists
    ON library_files_details (lower(btrim(value)), file_id)
    WHERE key = 'probe_music_tag_albumartist' AND ordinal = 0;
