-- What the files of each film and show have in picture, sound and languages,
-- for the filters of the video lists. Each list read the streams of every
-- episode for that. A task fills the table: triggers note what changed, and
-- until the task has looked, a reader asks the files of those titles itself.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

CREATE TABLE title_streams (
    title_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    field text NOT NULL,
    value text NOT NULL,
    PRIMARY KEY (title_id, field, value)
);

-- A film, show, season or episode whose files changed. One item can be here
-- many times: with one row each, no writer waits for another, and a change that
-- commits late is not lost with the row of an earlier one.
CREATE TABLE title_streams_due (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    entity_id uuid NOT NULL
);

CREATE FUNCTION title_streams_files() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO title_streams_due(entity_id)
        SELECT DISTINCT e.id FROM changed c
        JOIN entity_files ef ON ef.file_id = c.file_id
        JOIN entities e ON e.id = ef.entity_id
        WHERE e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;
CREATE FUNCTION title_streams_links() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO title_streams_due(entity_id)
        SELECT DISTINCT e.id FROM changed c JOIN entities e ON e.id = c.entity_id
        WHERE e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;
CREATE FUNCTION title_streams_status() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO title_streams_due(entity_id)
        SELECT e.id FROM entity_files ef JOIN entities e ON e.id = ef.entity_id
        WHERE ef.file_id = NEW.id AND e.kind IN ('movie', 'series', 'season', 'episode');
    RETURN NULL;
END $$;
CREATE FUNCTION title_streams_item() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        INSERT INTO title_streams_due(entity_id) VALUES (NEW.id);
    END IF;
    -- The show that it was in.
    IF OLD.parent_id IS NOT NULL AND (TG_OP = 'DELETE' OR OLD.parent_id IS DISTINCT FROM NEW.parent_id) THEN
        INSERT INTO title_streams_due(entity_id) VALUES (OLD.parent_id);
    END IF;
    RETURN NULL;
END $$;

CREATE TRIGGER title_streams_item_changed
    AFTER UPDATE OF available, parent_id, kind, dolby_vision, hdr10_plus, atmos ON entities
    FOR EACH ROW WHEN (NEW.kind IN ('movie', 'series', 'season', 'episode')
        AND (OLD.available, OLD.parent_id, OLD.kind, OLD.dolby_vision, OLD.hdr10_plus, OLD.atmos)
        IS DISTINCT FROM (NEW.available, NEW.parent_id, NEW.kind, NEW.dolby_vision, NEW.hdr10_plus, NEW.atmos))
    EXECUTE FUNCTION title_streams_item();
CREATE TRIGGER title_streams_item_removed AFTER DELETE ON entities
    FOR EACH ROW WHEN (OLD.kind IN ('season', 'episode')) EXECUTE FUNCTION title_streams_item();

CREATE TRIGGER title_streams_file_status AFTER UPDATE OF status ON library_files
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status) EXECUTE FUNCTION title_streams_status();

CREATE TRIGGER title_streams_linked AFTER INSERT ON entity_files
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_linked_again AFTER UPDATE ON entity_files
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_linked_before AFTER UPDATE ON entity_files
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();
CREATE TRIGGER title_streams_unlinked AFTER DELETE ON entity_files
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_links();

CREATE TRIGGER title_streams_probed AFTER INSERT ON file_streams
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();
CREATE TRIGGER title_streams_probed_again AFTER UPDATE ON file_streams
    REFERENCING NEW TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();
CREATE TRIGGER title_streams_forgotten AFTER DELETE ON file_streams
    REFERENCING OLD TABLE AS changed FOR EACH STATEMENT EXECUTE FUNCTION title_streams_files();

-- The task of the new server looks at all of them once.
INSERT INTO title_streams_due(entity_id)
    SELECT id FROM entities WHERE kind IN ('movie', 'series') AND available;
