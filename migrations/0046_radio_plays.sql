-- Stations that an account played, for "Recently played". One row for each
-- person and stream. A saved station can be removed and its play stays.
CREATE TABLE radio_plays (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    station_id uuid REFERENCES radio_stations(id) ON DELETE SET NULL,
    -- The station's ID in the public directory.
    station_uuid uuid,
    name text NOT NULL CHECK (length(btrim(name)) BETWEEN 1 AND 240),
    stream_url text NOT NULL CHECK (octet_length(stream_url) BETWEEN 1 AND 2048),
    image_url text CHECK (octet_length(image_url) BETWEEN 1 AND 2048),
    played_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, stream_url)
);
CREATE INDEX radio_plays_recent ON radio_plays (account_id, played_at DESC);
CREATE INDEX radio_plays_station ON radio_plays (station_id) WHERE station_id IS NOT NULL;
