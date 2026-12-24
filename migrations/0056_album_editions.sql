-- Which edition of its record the files of a matched album are.
CREATE TABLE album_editions (
    album_id uuid PRIMARY KEY REFERENCES music_albums (id) ON DELETE CASCADE,
    -- The catalogue release that was judged the best, with its own IDs.
    record_id uuid,
    record_title text,
    deezer text,
    apple text,
    barcode text,
    -- Our songs, how many of them the edition has at their length, and how
    -- many songs the edition has.
    songs integer NOT NULL,
    fitting integer NOT NULL,
    record_songs integer,
    -- Another edition fits just as well.
    tied boolean NOT NULL DEFAULT false,
    state text NOT NULL CHECK (state IN ('all', 'most', 'some', 'none_fits', 'unjudged', 'kept')),
    -- Changes with the file lengths and the matched record.
    files_version text NOT NULL,
    checked_at timestamptz NOT NULL DEFAULT now(),
    -- When a store was last asked for other editions.
    searched_at timestamptz
);
CREATE INDEX album_editions_unfit ON album_editions (album_id) WHERE state = 'none_fits';
