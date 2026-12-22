-- Details that a station keeps from the public directory it was added from.
ALTER TABLE radio_stations
    ADD COLUMN image_url text CHECK (octet_length(image_url) BETWEEN 1 AND 2048),
    ADD COLUMN country text CHECK (octet_length(country) BETWEEN 1 AND 120);
