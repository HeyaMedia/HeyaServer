-- A scan keeps its place: which job has settled which top folder.
ALTER TABLE scan_checkpoints ADD COLUMN settled_job bigint, ADD COLUMN settled_at timestamptz;

-- Files that a listing no longer showed. The end of the scan marks them
-- missing, or keeps them here for an administrator.
CREATE TABLE scan_missing (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    library_path_id uuid NOT NULL REFERENCES library_paths(id) ON DELETE CASCADE,
    job_id bigint NOT NULL,
    reason text NOT NULL CHECK (reason IN ('gone', 'folder_empty', 'over_limit', 'held', 'marked')),
    found_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX scan_missing_path ON scan_missing (library_path_id);
-- The files of one folder, missing ones too. Without it a folder scan reads the
-- whole library.
CREATE INDEX IF NOT EXISTS library_files_path_all ON library_files (library_path_id, path);
