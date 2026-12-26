-- When Heya last looked whether the files beside the media of a movie, series or
-- artist are complete. Without a row it looks as soon as it can.
CREATE TABLE saved_titles (
    entity_id uuid PRIMARY KEY REFERENCES entities (id) ON DELETE CASCADE,
    looked_at timestamptz NOT NULL
);
CREATE INDEX saved_titles_looked ON saved_titles (looked_at);
