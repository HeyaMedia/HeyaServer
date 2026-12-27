-- Who of the cast is on screen in a film or an episode, for the titles that
-- somebody started. Made once for each file, and again when the file changes.
SET LOCAL lock_timeout = '15s';

CREATE TABLE on_screen_files (
    file_id uuid PRIMARY KEY REFERENCES library_files(id) ON DELETE CASCADE,
    -- The content the times were read from.
    stamp text NOT NULL,
    state text NOT NULL CHECK (state IN ('working', 'ready', 'failed')),
    at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE on_screen_times (
    file_id uuid NOT NULL REFERENCES on_screen_files(file_id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    from_ms integer NOT NULL CHECK (from_ms >= 0),
    to_ms integer NOT NULL CHECK (to_ms > from_ms),
    -- The middle of the face, from 0 at the left edge to 1000.
    x smallint NOT NULL CHECK (x BETWEEN 0 AND 1000),
    PRIMARY KEY (file_id, person_id, from_ms)
);
CREATE INDEX on_screen_times_person ON on_screen_times (person_id);

-- Some sure faces of each person in a show, so that its other episodes know
-- them in other light and from other sides. They never leave the server.
CREATE TABLE known_faces (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    series_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    person_id uuid NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    -- The model that made the numbers.
    model text NOT NULL,
    face real[] NOT NULL CHECK (cardinality(face) = 128)
);
CREATE INDEX known_faces_series ON known_faces (series_id, person_id);
CREATE INDEX known_faces_person ON known_faces (person_id);
