-- The plan of an open playback, so that a server that starts goes on with the
-- streams of the one before it. A row goes away with its playback.
CREATE TABLE playback_plans (
    playback_id uuid PRIMARY KEY REFERENCES playback_sessions (id) ON DELETE CASCADE,
    state jsonb NOT NULL,
    -- Where each piece of the stream begins.
    boundaries bigint[] NOT NULL,
    -- The smaller copy of a song that it reads.
    song_copy text
);
