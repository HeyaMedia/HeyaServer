-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- "On this day" asks for the plays of one day of the month, or of the year.
-- It read all plays of the account for that.
CREATE INDEX play_events_day ON play_events (
    account_id, (extract(day FROM started_at AT TIME ZONE 'UTC')),
    (extract(month FROM started_at AT TIME ZONE 'UTC')), started_at, entity_id);
CREATE INDEX entity_progress_day ON entity_progress (
    account_id, (extract(day FROM last_played_at AT TIME ZONE 'UTC')),
    (extract(month FROM last_played_at AT TIME ZONE 'UTC')), last_played_at, entity_id)
    WHERE position_unit = 'ms' AND last_played_at IS NOT NULL;

-- These are read from their indexes alone, which works only for pages that a
-- vacuum has seen. A fifth of the rows, the default, does not change for days.
ALTER TABLE entity_copies SET (autovacuum_vacuum_scale_factor = 0.02);
ALTER TABLE entity_progress SET (autovacuum_vacuum_scale_factor = 0.02);
ALTER TABLE account_album_plays SET (autovacuum_vacuum_scale_factor = 0.02);
ALTER TABLE music_credits SET (autovacuum_vacuum_scale_factor = 0.02);
