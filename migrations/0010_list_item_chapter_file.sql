-- A file without chapter marks is one chapter of its audiobook. A queue or a
-- bookmark names it by the file, as bookmark_chapter_id names a marked chapter.
ALTER TABLE list_items
    ADD COLUMN bookmark_file_id uuid REFERENCES library_files(id) ON DELETE CASCADE,
    ADD CHECK (bookmark_chapter_id IS NULL OR bookmark_file_id IS NULL);
CREATE INDEX list_items_bookmark_file ON list_items (bookmark_file_id);
