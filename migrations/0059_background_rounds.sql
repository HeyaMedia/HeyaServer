-- Where each background pass stands, so that it reads only what changed since
-- its last round, also after a restart.
CREATE TABLE background_rounds (
    job text PRIMARY KEY,
    -- When the last finished round began.
    marked_at timestamptz NOT NULL,
    -- When the last walk through all songs began, and the song it has reached.
    -- No song while none is running.
    sweep_started_at timestamptz NOT NULL,
    sweep_after uuid,
    -- The change count that the last round saw, for a pass that compares one.
    changes bigint NOT NULL DEFAULT 0
);
