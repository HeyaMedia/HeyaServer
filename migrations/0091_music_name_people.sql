-- Which person a name stands for among the credits of one album artist, or of
-- one compilation album, when a credit has no ID of its own. It is worked out
-- from the other credits of the same library and rebuilt by the worker.
-- Deleting the rows takes it back; no credit is changed.
CREATE TABLE music_name_people (
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    scope_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    folded text NOT NULL,
    mbid uuid NOT NULL,
    PRIMARY KEY (library_id, scope_id, folded)
);
CREATE INDEX music_name_people_scope ON music_name_people (scope_id);
