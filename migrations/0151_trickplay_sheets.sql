-- The first sheet of each trickplay set, by its video. The page of trickplay
-- pictures asks which videos have one, and would read every file for it.
CREATE INDEX library_files_sheets ON library_files(primary_file_id)
    WHERE class = 'sidecar' AND status = 'ok' AND path LIKE '%.trickplay/%/0.jpg'
        AND primary_file_id IS NOT NULL;
