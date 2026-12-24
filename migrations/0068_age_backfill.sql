-- The ages of the titles that are there already. On its own: it writes every
-- season and episode, and locks only the rows that it writes, so reading goes on.
SELECT set_title_ages(ARRAY(SELECT id FROM entities WHERE kind IN ('movie','series')));
-- Seasons and episodes of no show have no rating.
UPDATE entities SET min_age = NULL WHERE kind IN ('season','episode') AND parent_id IS NULL;
