-- What MusicBrainz says about songs and albums beside their credits. Each
-- place, label and work is known by its MusicBrainz ID. Names are for display.
SET LOCAL lock_timeout = '15s';

-- Where a song or an album was recorded, mixed or mastered.
CREATE TABLE music_places (
    entity_id uuid NOT NULL REFERENCES entities ON DELETE CASCADE,
    role      text NOT NULL CHECK (role IN ('recorded', 'mixed', 'mastered', 'produced', 'engineered')),
    place     uuid NOT NULL,
    name      text NOT NULL CHECK (btrim(name) <> ''),
    -- The place is a city or a country, not a studio or a hall.
    area      boolean NOT NULL,
    -- The city or region of a studio.
    city      text,
    PRIMARY KEY (entity_id, role, place)
);
CREATE INDEX music_places_place ON music_places (place, entity_id);

-- The labels of the release that an album is. album_labels holds the names
-- from the file tags.
CREATE TABLE music_labels (
    album_id       uuid NOT NULL REFERENCES entities ON DELETE CASCADE,
    label          uuid NOT NULL,
    ordinal        integer NOT NULL CHECK (ordinal >= 0),
    name           text NOT NULL CHECK (btrim(name) <> ''),
    catalog_number text,
    PRIMARY KEY (album_id, label)
);
CREATE INDEX music_labels_label ON music_labels (label, album_id);

-- Songs that MusicBrainz marks as a cover of a work.
CREATE TABLE music_covers (
    track_id uuid NOT NULL REFERENCES entities ON DELETE CASCADE,
    work     uuid NOT NULL,
    PRIMARY KEY (track_id, work)
);
CREATE INDEX music_covers_work ON music_covers (work, track_id);
