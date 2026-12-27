-- How each song begins and ends, so that a player can let the next one begin
-- while it fades (MixRamp). A table of its own: the server before this one runs
-- on without it, and the large table of the analysis is not touched. The
-- analysis fills it for new songs, and a light pass for those from before.
-- The reference locks library_files for a moment. Give up rather than hold it.
SET LOCAL lock_timeout = '15s';

CREATE TABLE song_edges (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    -- Which measurement made it. A better one makes it again.
    version smallint NOT NULL CHECK (version > 0),
    -- Milliseconds from the first sample that is played. The length is that of the
    -- sound, which can differ from the one in the tags.
    length_ms integer NOT NULL CHECK (length_ms >= 0),
    -- Where the first sound begins and the last one ends. NULL for silence.
    sound_start_ms integer CHECK (sound_start_ms >= 0),
    sound_end_ms integer CHECK (sound_end_ms <= length_ms),
    -- Where the recording has faded in, and where it begins to fade out. NULL
    -- when it does not fade.
    fade_in_end_ms integer,
    fade_out_start_ms integer,
    -- The loudness of each tenth of a second, in steps of half an LU above -70
    -- LUFS: the first 60 seconds, and the last 60 on the same grid. The ending
    -- begins at its own place, because the last part of a tenth is left out.
    opening bytea NOT NULL CHECK (octet_length(opening) <= 600),
    ending bytea NOT NULL CHECK (octet_length(ending) <= 600),
    ending_start_ms integer NOT NULL CHECK (ending_start_ms BETWEEN 0 AND length_ms),
    CHECK ((sound_start_ms IS NULL) = (sound_end_ms IS NULL)),
    CHECK (sound_start_ms <= sound_end_ms),
    CHECK (fade_in_end_ms BETWEEN sound_start_ms AND sound_end_ms),
    CHECK (fade_out_start_ms BETWEEN sound_start_ms AND sound_end_ms)
);

-- When the light pass begins. It ends by itself within the hour.
INSERT INTO config(account_id,key,value) VALUES
    (NULL,'edges_schedule','23 * * * *'),
    (NULL,'edges_enabled','true')
ON CONFLICT DO NOTHING;
