-- The pictures beside the files of a title. The folder of a show also holds
-- all its episodes, and a card must not read those to find a few pictures.
CREATE INDEX IF NOT EXISTS library_files_artwork ON library_files (library_path_id, path)
    WHERE class = 'artwork' AND status = 'ok';
