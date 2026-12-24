-- How many files each library has and their bytes, kept like library_counts:
-- a statement that changes files adds one row for each library that it
-- touched, and a task folds them. Missing files do not count.
CREATE TABLE library_sizes (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    files bigint NOT NULL,
    bytes bigint NOT NULL
);

CREATE FUNCTION library_sizes_added() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_sizes(library_id, files, bytes)
        SELECT library_id, count(*), coalesce(sum(size_bytes), 0) FROM added
        WHERE status <> 'missing' GROUP BY library_id;
    RETURN NULL;
END $$;
CREATE FUNCTION library_sizes_removed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_sizes(library_id, files, bytes)
        SELECT library_id, -count(*), -coalesce(sum(size_bytes), 0) FROM removed
        -- The library itself can be on its way out.
        WHERE status <> 'missing' AND library_id IN (SELECT id FROM libraries)
        GROUP BY library_id;
    RETURN NULL;
END $$;
CREATE FUNCTION library_sizes_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_sizes(library_id, files, bytes)
        SELECT library_id, sum(files), sum(bytes) FROM (
            SELECT library_id, 1 AS files, size_bytes AS bytes FROM added
                WHERE status <> 'missing'
            UNION ALL
            SELECT library_id, -1, -size_bytes FROM removed WHERE status <> 'missing'
        ) change GROUP BY library_id
        HAVING sum(files) <> 0 OR sum(bytes) <> 0;
    RETURN NULL;
END $$;
CREATE TRIGGER library_files_sized AFTER INSERT ON library_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_added();
CREATE TRIGGER library_files_unsized AFTER DELETE ON library_files
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_removed();
CREATE TRIGGER library_files_resized AFTER UPDATE ON library_files
    REFERENCING OLD TABLE AS removed NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_sizes_changed();

-- The triggers lock out writers until this commits, so nothing is missed.
INSERT INTO library_sizes(library_id, files, bytes)
    SELECT library_id, count(*), sum(size_bytes) FROM library_files
    WHERE status <> 'missing' GROUP BY library_id;

-- The problems of a library, for its card.
CREATE INDEX IF NOT EXISTS library_files_problems ON library_files (library_path_id)
    WHERE status <> 'ok' OR last_error IS NOT NULL;
