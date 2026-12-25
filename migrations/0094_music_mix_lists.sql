-- The fixed song list of each of an account's mixes, so that a mix's page shows
-- what plays. This is content, not a cache of an answer.
SET LOCAL lock_timeout = '15s';

CREATE TABLE music_mix_lists (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    -- daily, favorites, rediscover, discovery, or the ID of a made mix.
    mix text NOT NULL,
    kind text NOT NULL,
    title text NOT NULL,
    description text NOT NULL,
    made_at timestamptz NOT NULL,
    -- When the mix ends, and when its set is looked at again.
    expires_at timestamptz NOT NULL,
    renew_at timestamptz NOT NULL,
    -- Grows each time the list is drawn anew.
    revision integer NOT NULL DEFAULT 1,
    -- How often the account asked for new mixes; it changes the draw.
    turn integer NOT NULL DEFAULT 0,
    -- The granted music libraries it was drawn from.
    libraries uuid[] NOT NULL,
    place integer NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, mix)
);

CREATE TABLE music_mix_songs (
    account_id uuid NOT NULL,
    mix text NOT NULL,
    position integer NOT NULL,
    song_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, mix, position),
    FOREIGN KEY (account_id, mix) REFERENCES music_mix_lists(account_id, mix) ON DELETE CASCADE
);

CREATE INDEX music_mix_songs_song ON music_mix_songs (song_id);
