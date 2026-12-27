-- New and coming releases of the artists in the libraries. A task takes them
-- from the saved metadata of an artist when that changed.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- Only releases of the last months and those to come. `cover` is the address
-- at the source, which clients never see.
CREATE TABLE artist_releases (
    artist_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    release_id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('Album','EP','Single')),
    title text NOT NULL,
    released_on date NOT NULL,
    cover text,
    PRIMARY KEY (artist_id, release_id)
);

-- Which saved metadata of an artist the rows above came from.
CREATE TABLE artist_releases_read (
    artist_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
    document_key text NOT NULL
);
