-- The server asks AcoustID itself, with a key that its owner approved there.
SET LOCAL lock_timeout = '15s';

CREATE TABLE acoustid_connection (
    id boolean PRIMARY KEY DEFAULT true CHECK (id),
    state text NOT NULL CHECK (state IN ('waiting', 'connected', 'refused')),
    sealed_key text,
    link text,
    code text,
    expires_at timestamptz,
    connected_at timestamptz,
    checked_at timestamptz NOT NULL DEFAULT now(),
    CHECK (state = 'refused' OR sealed_key IS NOT NULL),
    CHECK (state <> 'waiting' OR (link IS NOT NULL AND code IS NOT NULL AND expires_at IS NOT NULL))
);

-- What AcoustID said about one version of a file. A review shows it.
CREATE TABLE acoustid_answers (
    file_id uuid PRIMARY KEY REFERENCES library_files (id) ON DELETE CASCADE,
    stamp text NOT NULL,
    receipt uuid NOT NULL UNIQUE,
    candidates jsonb NOT NULL,
    asked_at timestamptz NOT NULL DEFAULT now()
);
