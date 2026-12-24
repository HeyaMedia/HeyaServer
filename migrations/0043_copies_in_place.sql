-- A reader finds the shown copy of a title without reading the titles
-- themselves: every list asks for this.
ALTER TABLE entity_copies
    ADD COLUMN library_id uuid,
    ADD COLUMN kind text,
    ADD COLUMN available boolean NOT NULL DEFAULT true,
    ADD COLUMN lossless boolean NOT NULL DEFAULT false,
    ADD COLUMN documented boolean NOT NULL DEFAULT false;
UPDATE entity_copies c
    SET library_id = e.library_id, kind = e.kind, available = e.available, lossless = e.lossless,
        documented = EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = e.id AND m.document_key IS NOT NULL)
    FROM entities e WHERE e.id = c.entity_id;
ALTER TABLE entity_copies ALTER COLUMN library_id SET NOT NULL, ALTER COLUMN kind SET NOT NULL;

-- A new row takes these from its item.
CREATE FUNCTION entity_copies_fill() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT e.library_id, e.kind, e.available, e.lossless,
           EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = e.id AND m.document_key IS NOT NULL)
        INTO NEW.library_id, NEW.kind, NEW.available, NEW.lossless, NEW.documented
        FROM entities e WHERE e.id = NEW.entity_id;
    RETURN NEW;
END $$;
CREATE TRIGGER entity_copies_filled BEFORE INSERT ON entity_copies
    FOR EACH ROW EXECUTE FUNCTION entity_copies_fill();

-- And follows it when it changes. Most items have no copy and no row.
CREATE FUNCTION entity_copies_follow_item() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE entity_copies SET library_id = NEW.library_id, kind = NEW.kind,
        available = NEW.available, lossless = NEW.lossless WHERE entity_id = NEW.id;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_copies_follow AFTER UPDATE OF library_id, kind, available, lossless ON entities
    FOR EACH ROW WHEN ((OLD.library_id, OLD.kind, OLD.available, OLD.lossless)
        IS DISTINCT FROM (NEW.library_id, NEW.kind, NEW.available, NEW.lossless))
    EXECUTE FUNCTION entity_copies_follow_item();
CREATE FUNCTION entity_copies_follow_record() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE entity_copies SET documented = NEW.document_key IS NOT NULL WHERE entity_id = NEW.entity_id;
    RETURN NULL;
END $$;
CREATE TRIGGER entity_metadata_copies_follow AFTER UPDATE OF document_key ON entity_metadata
    FOR EACH ROW WHEN ((OLD.document_key IS NULL) <> (NEW.document_key IS NULL))
    EXECUTE FUNCTION entity_copies_follow_record();

-- Genres of a whole library, from the index alone.
CREATE INDEX IF NOT EXISTS entities_details_genre ON entities_details (entity_id)
    INCLUDE (value) WHERE key='genre' AND octet_length(value)<=2500;
-- Titles with two files for one part.
DROP INDEX entity_files_entity_scope;
CREATE INDEX entity_files_entity_scope ON entity_files (entity_id, library_id) INCLUDE (part_number);
-- What the overview counts, and when the last answer came.
DROP INDEX library_files_sizes;
CREATE INDEX library_files_sizes ON library_files (library_id)
    INCLUDE (id, size_bytes, class, status, inspection_pending) WHERE status<>'missing';
CREATE INDEX entity_metadata_refreshed ON entity_metadata (refreshed_at) WHERE refreshed_at IS NOT NULL;
ANALYZE entity_copies;
