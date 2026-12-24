-- Internet radio stations of radio-browser.info. A background task reads the
-- whole directory once a day, so lists, counts and searches ask nobody.
CREATE TABLE radio_directory (
    single boolean PRIMARY KEY DEFAULT true CHECK (single),
    -- When it is read again. A run moves this ahead before it starts.
    due_at timestamptz NOT NULL DEFAULT now(),
    read_at timestamptz
);
INSERT INTO radio_directory DEFAULT VALUES;

CREATE TABLE radio_catalog (
    -- The ID that the directory gives the station.
    id uuid PRIMARY KEY,
    name text NOT NULL,
    -- Folded words: the names in the first line, then home page, place and tags.
    search text NOT NULL,
    -- The address in the directory, and the one to play. They differ when the
    -- station also answers over HTTPS.
    listed_url text NOT NULL,
    stream_url text NOT NULL,
    homepage text,
    image_url text,
    country text CHECK (country ~ '^[A-Z]{2}$'),
    country_name text,
    place text,
    languages text[] NOT NULL DEFAULT '{}',
    genres text[] NOT NULL DEFAULT '{}',
    codec text,
    bitrate_kbps integer,
    votes integer NOT NULL DEFAULT 0,
    clicks integer NOT NULL DEFAULT 0,
    working boolean NOT NULL,
    -- The better entry of the same station. Only that one is shown.
    same_as uuid REFERENCES radio_catalog(id) ON DELETE SET NULL,
    -- Complete readings in a row that did not have the station.
    missed smallint NOT NULL DEFAULT 0,
    -- Somebody looked at the station, so its host is asked whether it has HTTPS.
    https_wanted boolean NOT NULL DEFAULT false,
    https_asked_at timestamptz
);
CREATE INDEX radio_catalog_popular ON radio_catalog (clicks DESC, votes DESC, id)
    WHERE working AND same_as IS NULL;
CREATE INDEX radio_catalog_country ON radio_catalog (country, clicks DESC, votes DESC, id)
    WHERE working AND same_as IS NULL;
CREATE INDEX radio_catalog_search ON radio_catalog USING gin (search gin_trgm_ops)
    WHERE working AND same_as IS NULL;
CREATE INDEX radio_catalog_wanted ON radio_catalog (clicks DESC, id) WHERE https_wanted;
CREATE INDEX radio_catalog_asked ON radio_catalog (https_asked_at) WHERE https_asked_at IS NOT NULL;
CREATE INDEX radio_catalog_same ON radio_catalog (same_as) WHERE same_as IS NOT NULL;

-- Other names that people know a station by. They stay while the station is
-- away, so the ID has no foreign key.
CREATE TABLE radio_names (
    station_id uuid NOT NULL,
    name text NOT NULL,
    PRIMARY KEY (station_id, name)
);
INSERT INTO radio_names VALUES ('961b92e3-0601-11e8-ae97-52543be04c81', 'Aalborg Nærradio');
