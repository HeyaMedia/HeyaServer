-- How each voice of the radio host sounds, between two invented songs. Kept, so
-- that the whole server pays for each one once. Nothing of an account is in it.
SET LOCAL lock_timeout = '15s';

CREATE TABLE host_samples (
    voice text NOT NULL,
    language text NOT NULL,
    model text NOT NULL,
    -- The digest of what was sent. When the words change, it is made anew.
    request bytea NOT NULL CHECK (octet_length(request) = 32),
    said text NOT NULL,
    duration_ms bigint,
    -- MP3, about 100 KB.
    sound bytea NOT NULL,
    made_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (voice, language, model)
);
