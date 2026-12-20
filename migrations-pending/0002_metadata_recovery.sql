-- One private receipt can serve equivalent lookups in multiple libraries.
-- Keep each local intent unique. A changed intent detaches from its receipt.
DROP INDEX metadata_item_request;
CREATE INDEX metadata_item_request ON metadata_item(request_id) WHERE request_id IS NOT NULL;
CREATE INDEX metadata_recovery_due ON metadata_item(due,intent) WHERE state='failed';
CREATE INDEX metadata_pending_due ON metadata_item(due) WHERE state='pending';
ALTER TABLE metadata_snapshot ADD COLUMN receipt_polls integer NOT NULL DEFAULT 0;
UPDATE metadata_snapshot SET receipt_polls=attempts, attempts=0
    WHERE pending_request IS NOT NULL AND error_code IS NULL;

-- A status check consumes time, not an upstream retry. Clear its counter
-- only when ending the receipt or starting another one from scratch.
CREATE FUNCTION metadata_reset_polls() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.pending_request IS NULL THEN
        NEW.receipt_polls := 0;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER metadata_end_receipt BEFORE UPDATE OF pending_request ON metadata_snapshot
    FOR EACH ROW EXECUTE FUNCTION metadata_reset_polls();

-- Capture a catalog head before reconciliation. Resume one local page at a time.
CREATE TABLE metadata_recovery (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    stream_id uuid,
    head bigint,
    reset_revision boolean NOT NULL DEFAULT false,
    after_id uuid,
    after_language text,
    scope_after uuid,
    scopes_initialized boolean NOT NULL DEFAULT false,
    CHECK ((after_id IS NULL) = (after_language IS NULL)),
    CHECK ((stream_id IS NULL) = (head IS NULL))
);
INSERT INTO metadata_recovery DEFAULT VALUES;

-- A release group can acquire a track list without changing the group itself.
CREATE TABLE metadata_hierarchy_source (
    scope_id uuid REFERENCES metadata_hierarchy_job ON DELETE CASCADE,
    entity_id uuid NOT NULL,
    PRIMARY KEY (scope_id,entity_id)
);
CREATE INDEX metadata_hierarchy_source_change ON metadata_hierarchy_source(entity_id);

-- Coalesce release changes until the parent lane has capacity.
CREATE TABLE metadata_changed_scope (
    scope_id uuid PRIMARY KEY REFERENCES metadata_hierarchy_job ON DELETE CASCADE
);

-- Leave the old binding visible while a replacement obtains its first edition.
CREATE TABLE metadata_replacement (
    local_id text PRIMARY KEY REFERENCES metadata_item ON DELETE CASCADE,
    intent uuid NOT NULL,
    entity_id uuid NOT NULL,
    language text NOT NULL
);
CREATE INDEX metadata_replacement_target ON metadata_replacement(entity_id,language);

CREATE VIEW metadata_target AS
SELECT m.local_id,coalesce(r.entity_id,m.entity_id) AS entity_id,
       coalesce(r.language,m.language) AS language,m.state
FROM metadata_item m LEFT JOIN metadata_replacement r USING(local_id,intent);

-- Discard stale staged work when the operator or the scanner changes the intent.
CREATE FUNCTION metadata_detach_replacement() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM metadata_replacement WHERE local_id=OLD.local_id AND intent=OLD.intent;
    RETURN NEW;
END $$;
CREATE TRIGGER metadata_replaced AFTER UPDATE OF intent ON metadata_item
    FOR EACH ROW WHEN (NEW.intent <> OLD.intent) EXECUTE FUNCTION metadata_detach_replacement();
