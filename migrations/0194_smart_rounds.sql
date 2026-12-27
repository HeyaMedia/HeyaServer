-- The songs of smart playlists that change on chosen days: this round, and the
-- last one, whose songs rest.
SET LOCAL lock_timeout = '15s';

-- How such a playlist draws its songs: shares and days. Beside the rules and
-- not in them, because an older server refuses rules that it does not know.
ALTER TABLE lists ADD COLUMN mix jsonb;

CREATE TABLE smart_rounds (
    list_id uuid PRIMARY KEY REFERENCES lists(id) ON DELETE CASCADE,
    round integer NOT NULL,
    -- The rules it was drawn by. Others draw it anew.
    rules text NOT NULL,
    until timestamptz NOT NULL
);

CREATE TABLE smart_round_songs (
    list_id uuid NOT NULL REFERENCES smart_rounds(list_id) ON DELETE CASCADE,
    round integer NOT NULL,
    position integer NOT NULL,
    song_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    PRIMARY KEY (list_id, round, position)
);
CREATE INDEX smart_round_songs_song ON smart_round_songs (song_id);
