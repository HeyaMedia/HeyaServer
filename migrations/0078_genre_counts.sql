-- How many items of each genre a library holds, kept as library_counts is: a
-- change adds a row, so writers never wait for each other, and a task folds
-- them. Counting the genres of half a million songs at each page is too slow.
CREATE TABLE genre_counts (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    kind text NOT NULL,
    genre text NOT NULL,
    items bigint NOT NULL
);

-- A genre comes to or goes from an item. When the item itself is being
-- deleted it is no longer found here, and genre_counts_item has counted it.
CREATE FUNCTION genre_counts_detail() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.key = 'genre' AND octet_length(OLD.value) <= 2500 THEN
        INSERT INTO genre_counts(library_id, kind, genre, items)
            SELECT library_id, kind, OLD.value, -1 FROM entities
            WHERE id = OLD.entity_id AND available;
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.key = 'genre' AND octet_length(NEW.value) <= 2500 THEN
        INSERT INTO genre_counts(library_id, kind, genre, items)
            SELECT library_id, kind, NEW.value, 1 FROM entities
            WHERE id = NEW.entity_id AND available;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER genre_counted AFTER INSERT ON entities_details
    FOR EACH ROW WHEN (NEW.key = 'genre') EXECUTE FUNCTION genre_counts_detail();
CREATE TRIGGER genre_uncounted AFTER DELETE ON entities_details
    FOR EACH ROW WHEN (OLD.key = 'genre') EXECUTE FUNCTION genre_counts_detail();
CREATE TRIGGER genre_recounted AFTER UPDATE ON entities_details
    FOR EACH ROW WHEN ((OLD.key = 'genre' OR NEW.key = 'genre')
        AND (OLD.entity_id, OLD.key, OLD.value) IS DISTINCT FROM (NEW.entity_id, NEW.key, NEW.value))
    EXECUTE FUNCTION genre_counts_detail();

-- An item comes or goes with the genres it has.
CREATE FUNCTION genre_counts_item() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.available THEN
        INSERT INTO genre_counts(library_id, kind, genre, items)
            SELECT OLD.library_id, OLD.kind, value, -1 FROM entities_details
            WHERE entity_id = OLD.id AND key = 'genre' AND octet_length(value) <= 2500
              -- The library itself can be on its way out.
              AND EXISTS (SELECT FROM libraries WHERE id = OLD.library_id);
    END IF;
    IF TG_OP = 'UPDATE' AND NEW.available THEN
        INSERT INTO genre_counts(library_id, kind, genre, items)
            SELECT NEW.library_id, NEW.kind, value, 1 FROM entities_details
            WHERE entity_id = NEW.id AND key = 'genre' AND octet_length(value) <= 2500;
    END IF;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END $$;
CREATE TRIGGER entities_genres_gone BEFORE DELETE ON entities
    FOR EACH ROW EXECUTE FUNCTION genre_counts_item();
CREATE TRIGGER entities_genres_moved AFTER UPDATE OF available, kind, library_id ON entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id)
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id))
    EXECUTE FUNCTION genre_counts_item();

-- The triggers above lock out writers until this commits, so nothing is missed.
INSERT INTO genre_counts(library_id, kind, genre, items)
    SELECT e.library_id, e.kind, d.value, count(*)
    FROM entities_details d JOIN entities e ON e.id = d.entity_id AND e.available
    WHERE d.key = 'genre' AND octet_length(d.value) <= 2500
    GROUP BY e.library_id, e.kind, d.value;
ANALYZE genre_counts;
