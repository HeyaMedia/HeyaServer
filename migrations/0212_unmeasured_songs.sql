-- Songs whose sound cannot be measured, and why. A job that finds out notes it
-- here and ends, so that no later job tries the same file again.
SET LOCAL lock_timeout = '15s';

CREATE TABLE unmeasured_songs (
    file_id    uuid PRIMARY KEY REFERENCES library_files ON DELETE CASCADE,
    -- The content of the file that this is about. Another one is tried again.
    stamp      text NOT NULL,
    -- silent and short: nothing is wrong, there is nothing to measure.
    -- partly: a part of the song decodes. unreadable: too little of it.
    result     text NOT NULL CHECK (result IN ('silent', 'short', 'partly', 'unreadable')),
    -- The work that got nothing from it: loudness, fingerprint or analysis.
    parts      text[] NOT NULL,
    -- How much of the first ten minutes decodes.
    decoded_ms bigint NOT NULL CHECK (decoded_ms >= 0),
    -- What FFmpeg says of the file, without its name.
    reason     text,
    noted_at   timestamptz NOT NULL DEFAULT now()
);

-- These jobs failed for the sound of their file. Without them each song is
-- looked at once more, and noted. A new installation has no jobs yet.
DO $$
BEGIN
    IF to_regclass('river_job') IS NOT NULL THEN
        DELETE FROM river_job
        WHERE state = 'discarded'
          AND (kind IN ('track_loudness', 'track_fingerprint')
                   AND errors[array_upper(errors, 1)]->>'error' LIKE ANY (ARRAY[
                       '%loudness measurement failed', '%audio decode failed',
                       '%audio too short for Chromaprint'])
               OR kind = 'sonic_analysis'
                   AND errors[array_upper(errors, 1)]->>'error' LIKE ANY (ARRAY[
                       'decode_failed', 'job discarded by worker',
                       '%incomplete CLAP audio window']));
    END IF;
END $$;
