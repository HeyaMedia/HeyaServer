-- Printed credits need not resolve to a local artist. Keep each source's
-- ordering independent so a provider refresh cannot replace local credits.
CREATE TABLE music_contributors (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    source text NOT NULL CHECK (source IN ('local', 'provider', 'user')),
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    role text NOT NULL CHECK (role IN (
        'composer', 'lyricist', 'conductor', 'orchestra', 'ensemble', 'performer',
        'producer', 'engineer', 'mixer', 'remixer', 'arranger', 'featured', 'other'
    )),
    label text NOT NULL,
    name text NOT NULL CHECK (btrim(name) <> ''),
    join_phrase text,
    instrument text,
    artist_id uuid REFERENCES music_artists(id) ON DELETE SET NULL,
    musicbrainz_key uuid,
    UNIQUE (entity_id, source, ordinal)
);
CREATE INDEX music_contributors_artist ON music_contributors (artist_id, role, entity_id)
    WHERE artist_id IS NOT NULL;
CREATE INDEX music_contributors_mbid ON music_contributors (role, musicbrainz_key, entity_id)
    WHERE musicbrainz_key IS NOT NULL;
CREATE INDEX music_contributors_name ON music_contributors (role, lower(btrim(name)), entity_id);

-- A work credit belongs to a recording. Only an explicit work MBID can
-- connect it to another recording. Titles are display text, never join keys.
CREATE TABLE music_works (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    entity_id uuid NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
    source text NOT NULL CHECK (source IN ('local', 'provider', 'user')),
    ordinal integer NOT NULL CHECK (ordinal >= 0),
    musicbrainz_key uuid,
    title text,
    movement text,
    movement_number integer CHECK (movement_number > 0),
    movement_total integer CHECK (movement_total > 0),
    CHECK (musicbrainz_key IS NOT NULL OR title IS NOT NULL OR movement IS NOT NULL),
    UNIQUE (entity_id, source, ordinal)
);
CREATE INDEX music_works_mbid ON music_works (musicbrainz_key, entity_id)
    WHERE musicbrainz_key IS NOT NULL;
