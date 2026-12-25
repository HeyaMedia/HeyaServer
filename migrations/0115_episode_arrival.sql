-- The newest shows of the start page look up the last episode of every season.
-- From these two indexes alone, without a visit to the table.
SET LOCAL lock_timeout = '15s';
CREATE INDEX entities_episode_arrival ON entities (parent_id, id) INCLUDE (added_at)
    WHERE kind = 'episode' AND available;
CREATE INDEX entities_seasons ON entities (library_id) INCLUDE (id, parent_id)
    WHERE kind = 'season' AND available;
