-- One row per time something was played, for statistics over time. A play can
-- span several playback sessions, so it has its own ID. entity_progress keeps
-- one row per title and playback_sessions are deleted when they expire.
CREATE TABLE play_events (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    -- The latest session of this play. Not a reference: sessions expire first.
    playback_id uuid,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_position_ms bigint NOT NULL DEFAULT 0 CHECK (last_position_ms >= 0),
    -- Time really played, without pauses and seeks.
    played_ms bigint NOT NULL DEFAULT 0 CHECK (played_ms >= 0),
    -- Set in the transaction that raises entity_progress.play_count.
    completed boolean NOT NULL DEFAULT false,
    device_name text,
    CHECK (last_at >= started_at)
);
CREATE INDEX play_events_account ON play_events (account_id, started_at DESC);
CREATE INDEX play_events_entity ON play_events (entity_id, account_id, started_at DESC);
