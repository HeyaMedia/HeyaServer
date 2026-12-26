-- Files that Heya wrote beside the media, to know them again. A file whose
-- content is another one now belongs to whoever changed it.
CREATE TABLE saved_files (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    library_path_id uuid NOT NULL REFERENCES library_paths(id) ON DELETE CASCADE,
    path text COLLATE "C" NOT NULL,
    kind text NOT NULL CHECK (kind IN ('nfo', 'picture', 'trickplay')),
    entity_id uuid REFERENCES entities(id) ON DELETE SET NULL,
    source text, -- the address that a picture came from
    -- The file of another program that Heya added to. Its copy is in `replaced`.
    original_sha256 bytea CHECK (octet_length(original_sha256) = 32),
    size_bytes bigint NOT NULL,
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    -- What was there before, while the write is not known to be complete.
    before_sha256 bytea,
    finished_at timestamptz,
    UNIQUE (library_path_id, path)
);
CREATE INDEX saved_files_entity ON saved_files (entity_id);
