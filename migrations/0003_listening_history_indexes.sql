-- Seek by account and playback time, including finished and hidden items.
-- The continue-shelf index intentionally excludes those rows.
SET LOCAL lock_timeout = '5s';

CREATE INDEX entity_progress_listened
    ON entity_progress (account_id, last_played_at DESC, entity_id DESC)
    WHERE position_unit = 'ms' AND last_played_at IS NOT NULL;

-- Podcast episode IDs are derived by the client API. Fetch all timestamp ties
-- so its UUID tiebreaker can place them correctly across page boundaries.
CREATE INDEX podcast_state_listened
    ON podcast_state (account_id, last_played_at DESC)
    WHERE episode_key IS NOT NULL AND last_played_at IS NOT NULL;
