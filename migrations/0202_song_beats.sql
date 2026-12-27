-- The beats at both ends of a song, so that a player can lay the next one over
-- it as a DJ does. Measured beside song_edges, by the same pass.
-- The reference locks library_files for a moment.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

CREATE TABLE song_beats (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    -- Which measurement made it. A better one makes it again. A song without
    -- beats keeps a row with nothing else, so that nobody measures it twice.
    version smallint NOT NULL CHECK (version > 0),
    -- The one tempo of the song. NULL without a steady beat.
    tempo_bpm real CHECK (tempo_bpm > 0),
    -- All times are milliseconds from the first sample that is played: the time
    -- between two beats, and where the first whole bar begins. The others follow
    -- every four beats. NULL when this end has no steady beat.
    start_beat_ms double precision CHECK (start_beat_ms > 0),
    start_bar_ms double precision,
    -- The first moment that is loud enough for a mix.
    start_from_ms integer,
    -- One byte for each bar, in steps of half a dB above -70 dB: the bass, and
    -- all of the sound.
    start_low bytea CHECK (octet_length(start_low) BETWEEN 1 AND 64),
    start_all bytea CHECK (octet_length(start_all) = octet_length(start_low)),
    -- The same for the end, with the last moment that is loud enough.
    end_beat_ms double precision CHECK (end_beat_ms > 0),
    end_bar_ms double precision,
    end_to_ms integer,
    end_low bytea CHECK (octet_length(end_low) BETWEEN 1 AND 64),
    end_all bytea CHECK (octet_length(end_all) = octet_length(end_low)),
    CHECK (num_nulls(start_beat_ms,start_bar_ms,start_from_ms,start_low,start_all) IN (0,5)),
    CHECK (num_nulls(end_beat_ms,end_bar_ms,end_to_ms,end_low,end_all) IN (0,5))
);
