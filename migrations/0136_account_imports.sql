-- One row for the last import of an account from each source. A running import
-- keeps its place here, so that a restart goes on where it stood. No token,
-- address or account name of the service is kept.
CREATE TABLE account_imports (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    source text NOT NULL CHECK (source IN ('listenbrainz','lastfm','plex_lists','plex_plays')),
    id uuid NOT NULL UNIQUE,
    state text NOT NULL DEFAULT 'running'
        CHECK (state IN ('running','done','stopped','failed')),
    error text,
    wanted jsonb NOT NULL DEFAULT '{}',
    -- json, not jsonb: a title can hold a NUL character.
    place json,
    counts jsonb NOT NULL DEFAULT '{}',
    -- Starts since the last progress.
    starts integer NOT NULL DEFAULT 0,
    started_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, source)
);
