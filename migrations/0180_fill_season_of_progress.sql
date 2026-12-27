-- The seasons of 0164 for the progress that is here. On its own: together with
-- the new column, nobody could read progress until all rows were written.
-- Filling the column changes nothing of a profile.
SET LOCAL lock_timeout = '15s';
ALTER TABLE entity_progress DISABLE TRIGGER profile_updated;
UPDATE entity_progress p SET season_id = e.parent_id FROM entities e
    WHERE e.id = p.entity_id AND e.kind = 'episode';
ALTER TABLE entity_progress ENABLE TRIGGER profile_updated;
