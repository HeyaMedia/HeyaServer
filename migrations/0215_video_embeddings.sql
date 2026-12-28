-- Keep upgrades possible without pgvector. As for music, cast the array to
-- a vector only in the search that needs it.
CREATE TABLE video_embeddings (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
    model text NOT NULL,
    fingerprint bytea NOT NULL,
    terms text[] NOT NULL DEFAULT '{}',
    embedding real[] NOT NULL CHECK (array_ndims(embedding) = 1 AND cardinality(embedding) = 384)
);
