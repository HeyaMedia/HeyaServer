-- Short lists and counts that pages need, kept as the data changes.
--
-- Titles without a metadata row, and primary files without a title. Both are a
-- few among hundreds of thousands, and finding them meant comparing two whole
-- tables. The lists may name one too many, never one too few: whoever reads
-- them still asks whether the other row is missing. So nothing here has to wait
-- for a lock on a title or a file.
CREATE TABLE entities_unlisted (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE
);
CREATE TABLE library_files_untitled (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE
);

CREATE FUNCTION entities_unlisted_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO entities_unlisted(entity_id) SELECT id FROM added ORDER BY id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION entities_unlisted_listed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM entities_unlisted u USING added a WHERE u.entity_id = a.entity_id;
    RETURN NULL;
END $$;
CREATE FUNCTION entities_unlisted_again() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- The title itself can be on its way out.
    INSERT INTO entities_unlisted(entity_id)
        SELECT e.id FROM removed r JOIN entities e ON e.id = r.entity_id ORDER BY e.id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_unlisted_new AFTER INSERT ON entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_new();
CREATE TRIGGER entity_metadata_listed AFTER INSERT ON entity_metadata
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_listed();
CREATE TRIGGER entity_metadata_unlisted AFTER DELETE ON entity_metadata
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION entities_unlisted_again();

CREATE FUNCTION library_files_untitled_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_files_untitled(file_id)
        SELECT id FROM added WHERE class = 'primary' ORDER BY id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION library_files_untitled_class() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_files_untitled(file_id) VALUES (NEW.id) ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE FUNCTION library_files_untitled_linked() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM library_files_untitled u USING added a WHERE u.file_id = a.file_id;
    RETURN NULL;
END $$;
CREATE FUNCTION library_files_untitled_again() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- The file itself can be on its way out, and another title can still have it.
    INSERT INTO library_files_untitled(file_id)
        SELECT DISTINCT f.id FROM removed r JOIN library_files f ON f.id = r.file_id
        WHERE f.class = 'primary' ORDER BY f.id
        ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER library_files_untitled_new AFTER INSERT ON library_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_new();
-- A probe changes neither, so it only pays for this comparison.
CREATE TRIGGER library_files_untitled_class AFTER UPDATE OF class ON library_files
    FOR EACH ROW WHEN (NEW.class = 'primary' AND OLD.class IS DISTINCT FROM NEW.class)
    EXECUTE FUNCTION library_files_untitled_class();
CREATE TRIGGER entity_files_titled AFTER INSERT ON entity_files
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_linked();
CREATE TRIGGER entity_files_untitled AFTER DELETE ON entity_files
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION library_files_untitled_again();

-- How many titles begin with each character, for the letters beside a list. A
-- change adds rows and a task folds them, as for `genre_counts`, so the sum is
-- right at any moment and no writer waits for another. The collation is that of
-- `entities.sort_title`: the reader takes the order of the letters from it.
CREATE TABLE letter_counts (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    kind text NOT NULL,
    first text COLLATE "C" NOT NULL,
    items bigint NOT NULL
);
CREATE INDEX letter_counts_list ON letter_counts (library_id, kind);

CREATE FUNCTION letter_counts_added() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO letter_counts(library_id, kind, first, items)
        SELECT library_id, kind, left(sort_title, 1), count(*) FROM added
        WHERE available GROUP BY 1, 2, 3;
    RETURN NULL;
END $$;
CREATE FUNCTION letter_counts_removed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO letter_counts(library_id, kind, first, items)
        SELECT library_id, kind, left(sort_title, 1), -count(*) FROM removed
        -- The library itself can be on its way out.
        WHERE available AND library_id IN (SELECT id FROM libraries) GROUP BY 1, 2, 3;
    RETURN NULL;
END $$;
CREATE FUNCTION letter_counts_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.available THEN
        INSERT INTO letter_counts(library_id, kind, first, items)
            VALUES (OLD.library_id, OLD.kind, left(OLD.sort_title, 1), -1);
    END IF;
    IF NEW.available THEN
        INSERT INTO letter_counts(library_id, kind, first, items)
            VALUES (NEW.library_id, NEW.kind, left(NEW.sort_title, 1), 1);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_letters_added AFTER INSERT ON entities
    REFERENCING NEW TABLE AS added
    FOR EACH STATEMENT EXECUTE FUNCTION letter_counts_added();
CREATE TRIGGER entities_letters_removed AFTER DELETE ON entities
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT EXECUTE FUNCTION letter_counts_removed();
CREATE TRIGGER entities_letters_changed
    AFTER UPDATE OF sort_title, available, kind, library_id ON entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id, left(OLD.sort_title, 1))
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id, left(NEW.sort_title, 1)))
    EXECUTE FUNCTION letter_counts_changed();

-- The triggers lock out writers until this commits, so nothing is missed.
INSERT INTO letter_counts(library_id, kind, first, items)
    SELECT library_id, kind, left(sort_title, 1), count(*) FROM entities
    WHERE available GROUP BY 1, 2, 3;
INSERT INTO entities_unlisted(entity_id)
    SELECT e.id FROM entities e
    WHERE NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = e.id);
INSERT INTO library_files_untitled(file_id)
    SELECT f.id FROM library_files f WHERE f.class = 'primary'
      AND NOT EXISTS (SELECT FROM entity_files x WHERE x.file_id = f.id);
ANALYZE entities_unlisted;
ANALYZE library_files_untitled;
ANALYZE letter_counts;

-- The primary files that are there, counted without reading the files.
CREATE INDEX library_files_primaries ON library_files (library_id)
    WHERE class = 'primary' AND status <> 'missing';

-- The copies of one title, group by group, without reading the table.
CREATE INDEX entity_copies_grouped ON entity_copies (kind, group_id)
    INCLUDE (library_id, entity_id, lossless, documented) WHERE available;
