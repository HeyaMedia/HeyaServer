-- One album lists a recording once; further files of it belong to that song.
-- A row per song that was joined away: its key, so that a scan puts such a file
-- on the song that stayed; its ID, so that an old link still leads there; and
-- what was there before.
CREATE TABLE song_joins (
    gone_id uuid PRIMARY KEY,
    gone_key text NOT NULL,
    library_id uuid NOT NULL REFERENCES libraries ON DELETE CASCADE,
    into_id uuid NOT NULL REFERENCES entities ON DELETE CASCADE,
    album_id uuid NOT NULL,
    kept jsonb NOT NULL,
    joined_at timestamptz NOT NULL DEFAULT now(),
    -- Set when the join was taken back: the two are never joined again.
    undone_at timestamptz
);
CREATE INDEX idx_song_joins_key ON song_joins (library_id, gone_key);
CREATE INDEX idx_song_joins_into ON song_joins (into_id);
