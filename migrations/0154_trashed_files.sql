-- Files that an administrator moved into the trash of their library folder.
-- They lie in `.heya-trash/<removal_id>/<path>` there.
CREATE TABLE trashed_files (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    -- One press of the button. Its files are put back together.
    removal_id uuid NOT NULL,
    library_path_id uuid NOT NULL REFERENCES library_paths (id) ON DELETE CASCADE,
    -- The row of the file stays, as missing.
    file_id uuid REFERENCES library_files (id) ON DELETE SET NULL,
    path text COLLATE "C" NOT NULL,
    size_bytes bigint NOT NULL,
    -- With the size it tells that the file is still the same.
    modified_us bigint NOT NULL,
    removed_by uuid REFERENCES accounts (id) ON DELETE SET NULL,
    removed_at timestamptz NOT NULL DEFAULT now(),
    -- Null while the file may still be at its old place.
    moved_at timestamptz,
    UNIQUE (removal_id, library_path_id, path)
);
CREATE INDEX trashed_files_file ON trashed_files (file_id);
CREATE INDEX trashed_files_path ON trashed_files (library_path_id);
CREATE INDEX trashed_files_by ON trashed_files (removed_by);
