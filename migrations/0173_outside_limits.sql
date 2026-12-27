-- Limits for players outside the home networks, for the server and for each
-- account, and the end of a video that is paused for long.
SET LOCAL lock_timeout = '15s';

-- One row. Null is no limit.
CREATE TABLE stream_limits (
    only_one boolean PRIMARY KEY DEFAULT true CHECK (only_one),
    -- Players of one account.
    max_streams integer CHECK (max_streams BETWEEN 1 AND 100),
    max_video_height integer CHECK (max_video_height BETWEEN 144 AND 8640),
    max_video_kbps integer CHECK (max_video_kbps BETWEEN 500 AND 200000),
    max_music_kbps integer CHECK (max_music_kbps BETWEEN 128 AND 10000),
    pause_minutes integer CHECK (pause_minutes BETWEEN 5 AND 1440)
);
INSERT INTO stream_limits DEFAULT VALUES;

-- Null is the limit of the server, and 0 is none.
ALTER TABLE accounts
    ADD COLUMN outside_max_streams integer,
    ADD COLUMN outside_max_video_height integer,
    ADD COLUMN outside_max_video_kbps integer,
    ADD COLUMN outside_max_music_kbps integer;

ALTER TABLE playback_sessions
    ADD COLUMN outside boolean NOT NULL DEFAULT false,
    ADD COLUMN paused_at timestamptz;
