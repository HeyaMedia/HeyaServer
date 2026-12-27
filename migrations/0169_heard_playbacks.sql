-- Whether a playback runs now. A ticket lives for hours, also after its player
-- went away, and `last_observed_at` is the clock of the player.
SET LOCAL lock_timeout = '15s';
ALTER TABLE playback_sessions
    -- The server's time of the last sign that a player has this open. Null for a
    -- song that is only loaded ahead, and after the player stopped.
    ADD COLUMN heard_at timestamptz,
    ADD COLUMN paused boolean NOT NULL DEFAULT false;
