-- How a picture looks, measured once: a grey thumbnail as it is, one with the
-- even border cut off, a colour thumbnail and how much detail it shows.
CREATE TABLE music_picture_marks (
    source text PRIMARY KEY,
    width integer NOT NULL,
    height integer NOT NULL,
    mark bytea NOT NULL,
    trimmed bytea NOT NULL,
    colour bytea NOT NULL,
    sharpness real NOT NULL
);
COMMENT ON COLUMN music_picture_marks.source IS 'The address of a provider picture, or the identity of a file picture, which changes with the file';

-- The picture of an album that was judged better than the provider's: a file of
-- the library, or another address. A cover chosen by hand comes before it, and
-- it is judged again when the provider gives another picture than instead_of.
CREATE TABLE music_cover_choices (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
    library_path_id uuid,
    path text,
    url text,
    instead_of text NOT NULL,
    decided_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((url IS NULL) = (path IS NOT NULL AND library_path_id IS NOT NULL))
);
