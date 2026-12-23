-- Artists are looked up by name for each published folder and matched artist.
CREATE INDEX IF NOT EXISTS entities_artist_name
    ON entities (lower(btrim(title)), library_id)
    WHERE kind = 'artist';

-- The other songs of a folder are read while the library is locked. Without
-- this, one folder reads every path of the library.
CREATE INDEX IF NOT EXISTS library_files_folder
    ON library_files (library_path_id, (regexp_replace(path, '/[^/]*$', '')))
    WHERE class = 'primary' AND status = 'ok';

-- Activity and library pages count the media files of a library.
CREATE INDEX IF NOT EXISTS library_files_counted
    ON library_files (library_id)
    WHERE status <> 'missing' AND class IN ('primary', 'extra');
