-- The people and works of the Credits page. Who is who depends on every credit
-- (a name without an ID belongs to the only ID it has elsewhere), so a page
-- cannot work it out for itself. A task compares these rows with the credits
-- after they change, and writes only the rows that differ.
CREATE TABLE music_role_people (
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    -- The hash of all other columns.
    fingerprint uuid NOT NULL,
    role text NOT NULL,
    key text NOT NULL,
    name text NOT NULL,
    -- Every spelling, one on each line, for the search.
    spellings text NOT NULL,
    mbid uuid,
    artist_id uuid,
    tracks integer NOT NULL,
    albums integer NOT NULL,
    PRIMARY KEY (library_id, fingerprint)
);
CREATE INDEX music_role_people_role ON music_role_people(role);

CREATE TABLE music_work_titles (
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    fingerprint uuid NOT NULL,
    key text NOT NULL,
    title text NOT NULL,
    spellings text NOT NULL,
    mbid uuid,
    composer_keys text[] NOT NULL,
    composers text[] NOT NULL,
    recordings integer NOT NULL,
    movements integer NOT NULL,
    PRIMARY KEY (library_id, fingerprint)
);
