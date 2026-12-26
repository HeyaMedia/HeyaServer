-- The video that saved seek-bar pictures belong to, so that they can go along
-- when it gets another name.
ALTER TABLE saved_files
    ADD COLUMN file_id uuid REFERENCES library_files (id) ON DELETE SET NULL;
CREATE INDEX saved_files_file ON saved_files (file_id) WHERE file_id IS NOT NULL;
