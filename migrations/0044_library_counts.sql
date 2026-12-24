-- How many items of each kind a library holds. Every overview shows this, and
-- counting hundreds of thousands of songs each time is slow. An item that comes
-- or goes adds a row, so writers never wait for each other. A task folds the
-- rows of a library and kind into one. The sum is right at any moment.
CREATE TABLE library_counts (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    kind text NOT NULL,
    items bigint NOT NULL,
    -- Those without a parent.
    roots bigint NOT NULL
);

CREATE FUNCTION library_counts_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' AND OLD.available THEN
        INSERT INTO library_counts(library_id, kind, items, roots)
            SELECT OLD.library_id, OLD.kind, -1, -(OLD.parent_id IS NULL)::int
            -- The library itself can be on its way out.
            WHERE TG_OP <> 'DELETE' OR EXISTS (SELECT FROM libraries WHERE id = OLD.library_id);
    END IF;
    IF TG_OP <> 'DELETE' AND NEW.available THEN
        INSERT INTO library_counts(library_id, kind, items, roots)
            VALUES (NEW.library_id, NEW.kind, 1, (NEW.parent_id IS NULL)::int);
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_counted AFTER INSERT OR DELETE ON entities
    FOR EACH ROW EXECUTE FUNCTION library_counts_note();
CREATE TRIGGER entities_recounted AFTER UPDATE OF available, kind, library_id, parent_id ON entities
    FOR EACH ROW WHEN ((OLD.available, OLD.kind, OLD.library_id, OLD.parent_id IS NULL)
        IS DISTINCT FROM (NEW.available, NEW.kind, NEW.library_id, NEW.parent_id IS NULL))
    EXECUTE FUNCTION library_counts_note();

-- The triggers above lock out writers until this commits, so nothing is missed.
INSERT INTO library_counts(library_id, kind, items, roots)
    SELECT library_id, kind, count(*), count(*) FILTER (WHERE parent_id IS NULL)
    FROM entities WHERE available GROUP BY library_id, kind;
ANALYZE library_counts;
