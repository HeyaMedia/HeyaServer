-- How far the kept listens of an account have been compared with its songs.
SET LOCAL lock_timeout = '15s';

CREATE TABLE outside_seen (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    -- Songs with an ID up to here were compared.
    song uuid NOT NULL,
    -- The libraries and the age limit at that time. When they change, all songs
    -- are compared again.
    open text NOT NULL
);

-- The kept listens that a new song can be: by its name, or by its recording.
CREATE INDEX outside_listens_names ON outside_listens (account_id, title_key);
CREATE INDEX outside_listens_recording ON outside_listens (account_id, recording)
    WHERE recording IS NOT NULL;
