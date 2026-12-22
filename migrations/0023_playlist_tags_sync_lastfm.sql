-- Descriptions and tags of playlists, their links to ListenBrainz playlists,
-- and the delivery of listens to Last.fm.
ALTER TABLE lists
    ADD COLUMN description text CHECK (octet_length(description) BETWEEN 1 AND 8000),
    ADD COLUMN tags text[] NOT NULL DEFAULT '{}' CHECK (cardinality(tags) <= 20),
    ADD CHECK (type = 'playlist' OR (description IS NULL AND tags = '{}'));

-- A playlist that follows, or stays equal to, a ListenBrainz playlist.
CREATE TABLE playlist_links (
    list_id uuid PRIMARY KEY REFERENCES lists(id) ON DELETE CASCADE,
    service text NOT NULL CHECK (service IN ('listenbrainz')),
    remote_id uuid NOT NULL,
    -- Read only: the server never changes the remote playlist.
    follow boolean NOT NULL DEFAULT false,
    -- The kind of a generated playlist, so that a new edition replaces the old.
    series text,
    -- The songs, name and description as of the last successful sync.
    state jsonb NOT NULL,
    synced_at timestamptz,
    attempted_at timestamptz,
    error text
);

-- When a listen needs no further work for Last.fm. See scrobbled_at.
ALTER TABLE play_events ADD COLUMN lastfm_sent_at timestamptz;

CREATE INDEX play_events_lastfm ON play_events (account_id, started_at)
    WHERE completed AND lastfm_sent_at IS NULL;
