-- The matching queue holds songs, albums, artists and episodes. With their
-- kind beside them, the next ones of a kind are read without the others.
ALTER TABLE entity_metadata ADD COLUMN kind text;
UPDATE entity_metadata m SET kind = e.kind FROM entities e WHERE e.id = m.entity_id;
ALTER TABLE entity_metadata ALTER COLUMN kind SET NOT NULL;

CREATE FUNCTION entity_metadata_kind() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- An item never changes its kind.
    SELECT kind INTO NEW.kind FROM entities WHERE id = NEW.entity_id;
    RETURN NEW;
END $$;
CREATE TRIGGER entity_metadata_kind BEFORE INSERT ON entity_metadata
    FOR EACH ROW EXECUTE FUNCTION entity_metadata_kind();

CREATE INDEX entity_metadata_queue ON entity_metadata (match_state, kind, next_retry_at, entity_id);
