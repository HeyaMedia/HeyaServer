-- Faces of one person over a whole title, and the names that people gave them.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- Faces in one file that are surely one person. Without a person, nobody of
-- the cast was like them.
CREATE TABLE on_screen_groups (
    file_id uuid NOT NULL REFERENCES on_screen_files(file_id) ON DELETE CASCADE,
    face_group integer NOT NULL,
    person_id uuid REFERENCES people(id) ON DELETE SET NULL,
    -- The middle of all its faces.
    face real[] NOT NULL CHECK (cardinality(face) = 128),
    PRIMARY KEY (file_id, face_group)
);
CREATE INDEX on_screen_groups_person ON on_screen_groups (person_id);

-- When a group is in the picture, whether it has a name or not.
CREATE TABLE on_screen_faces (
    file_id uuid NOT NULL,
    face_group integer NOT NULL,
    from_ms integer NOT NULL CHECK (from_ms >= 0),
    to_ms integer NOT NULL CHECK (to_ms > from_ms),
    x smallint NOT NULL CHECK (x BETWEEN 0 AND 1000),
    PRIMARY KEY (file_id, face_group, from_ms),
    FOREIGN KEY (file_id, face_group) REFERENCES on_screen_groups ON DELETE CASCADE
);

-- The group that a time came from. None while the file is being looked at.
ALTER TABLE on_screen_times ADD COLUMN face_group integer;

-- Who somebody said that a face is. It belongs to the film or the show, so it
-- stays when a file is replaced. Without a person: nobody of the cast.
CREATE TABLE named_faces (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    person_id uuid REFERENCES people(id) ON DELETE CASCADE,
    model text NOT NULL,
    face real[] NOT NULL CHECK (cardinality(face) = 128),
    named_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX named_faces_entity ON named_faces (entity_id);
CREATE INDEX named_faces_person ON named_faces (person_id);
