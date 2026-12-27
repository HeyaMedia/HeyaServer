-- The season of a watched episode. An account has tens of thousands of them,
-- and Home, the lists by watch state and the suggestions looked each of them up
-- to group them by season.
ALTER TABLE entity_progress ADD COLUMN season_id uuid;

CREATE OR REPLACE FUNCTION progress_of_song() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT e.kind = 'track', CASE WHEN e.kind = 'episode' THEN e.parent_id END
        INTO NEW.of_song, NEW.season_id FROM entities e WHERE e.id = NEW.entity_id;
    NEW.of_song := coalesce(NEW.of_song, false);
    RETURN NEW;
END $$;

-- An episode can move to another season.
CREATE FUNCTION progress_season_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE entity_progress SET season_id = CASE WHEN NEW.kind = 'episode' THEN NEW.parent_id END
        WHERE entity_id = NEW.id;
    RETURN NULL;
END $$;
CREATE TRIGGER entities_progress_season AFTER UPDATE OF parent_id, kind ON entities
    FOR EACH ROW WHEN ((OLD.kind = 'episode' OR NEW.kind = 'episode')
        AND (OLD.parent_id IS DISTINCT FROM NEW.parent_id OR OLD.kind IS DISTINCT FROM NEW.kind))
    EXECUTE FUNCTION progress_season_moved();

-- Filling the column changes nothing of a profile.
ALTER TABLE entity_progress DISABLE TRIGGER profile_updated;
UPDATE entity_progress p SET season_id = e.parent_id FROM entities e
    WHERE e.id = p.entity_id AND e.kind = 'episode';
ALTER TABLE entity_progress ENABLE TRIGGER profile_updated;
