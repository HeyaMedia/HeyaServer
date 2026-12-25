-- Subtitles from OpenSubtitles.com, now asked by the media server itself.

-- What each account downloaded on a day (UTC), so that nobody uses up the
-- allowance for all. Days that are over are removed when a new one is written.
CREATE TABLE subtitle_downloads (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    day date NOT NULL,
    downloads integer NOT NULL CHECK (downloads >= 0),
    PRIMARY KEY (account_id, day)
);

ALTER TABLE file_streams
    -- The file at the provider, so that the same one is not downloaded twice.
    ADD COLUMN provider_file bigint CHECK (provider_file > 0),
    ADD CONSTRAINT file_streams_provider_file_named
        CHECK (provider_file IS NULL OR provider IS NOT NULL);

-- Whether an account may download subtitles. Administrators always may.
ALTER TABLE accounts ADD COLUMN may_fetch_subtitles boolean NOT NULL DEFAULT true;
