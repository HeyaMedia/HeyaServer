-- Joined names from file tags that the metadata service was asked about:
-- whether MusicBrainz has an artist of exactly this name. The credit rule keeps
-- such a name whole, and does not take that ID for one of its parts.
CREATE TABLE music_artist_names(
    name text PRIMARY KEY CHECK (name <> ''),
    mbid uuid,
    title text,
    checked_at timestamptz,
    CHECK ((mbid IS NULL) = (title IS NULL)),
    CHECK (mbid IS NULL OR checked_at IS NOT NULL)
);
CREATE INDEX music_artist_names_mbid ON music_artist_names(mbid) WHERE mbid IS NOT NULL;
CREATE INDEX music_artist_names_due ON music_artist_names(checked_at NULLS FIRST)
    WHERE mbid IS NULL;
