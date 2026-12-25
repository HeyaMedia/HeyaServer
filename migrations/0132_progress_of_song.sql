-- Which progress belongs to a song. An account has tens of thousands of played
-- songs, and the Continue shelf looked each of them up to leave it out.
ALTER TABLE entity_progress ADD COLUMN of_song boolean NOT NULL DEFAULT false;

CREATE FUNCTION progress_of_song() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.of_song := EXISTS (SELECT FROM entities WHERE id = NEW.entity_id AND kind = 'track');
    RETURN NEW;
END $$;
CREATE TRIGGER entity_progress_of_song BEFORE INSERT OR UPDATE OF entity_id, of_song
    ON entity_progress FOR EACH ROW EXECUTE FUNCTION progress_of_song();

-- Filling the column changes nothing of a profile.
ALTER TABLE entity_progress DISABLE TRIGGER profile_updated;
UPDATE entity_progress p SET of_song = true FROM entities e
    WHERE e.id = p.entity_id AND e.kind = 'track';
ALTER TABLE entity_progress ENABLE TRIGGER profile_updated;

CREATE INDEX entity_progress_watched ON entity_progress (account_id)
    WHERE NOT of_song AND (finished OR position > 0 OR reading_progression > 0);
