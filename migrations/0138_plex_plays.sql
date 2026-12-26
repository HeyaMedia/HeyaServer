-- What one account brought over from a service: films, episodes and songs
-- watched and listened to there. One row per account tells of the last import,
-- and the items hold what one undo puts back.
CREATE TABLE play_imports (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    at timestamptz NOT NULL,
    undone_at timestamptz
);

-- The numbers of the last import, per kind of title.
CREATE TABLE play_import_kinds (
    account_id uuid NOT NULL REFERENCES play_imports(account_id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('movie', 'episode', 'track')),
    found integer NOT NULL,
    unsure integer NOT NULL,
    missing integer NOT NULL,
    left_out integer NOT NULL,
    watched integer NOT NULL,
    resume integer NOT NULL,
    plays_dated integer NOT NULL,
    plays_only_counted integer NOT NULL,
    already_here integer NOT NULL,
    newer_here integer NOT NULL,
    PRIMARY KEY (account_id, kind)
);

-- The state of a title before the first import and after the latest one. An
-- undo restores a title only while it still is as the import left it.
CREATE TABLE play_import_items (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    had_row boolean NOT NULL,
    before_position bigint,
    before_unit text,
    before_finished boolean,
    before_count integer,
    before_last timestamptz,
    before_updated timestamptz,
    after_position bigint NOT NULL,
    after_unit text NOT NULL,
    after_finished boolean NOT NULL,
    after_count integer NOT NULL,
    after_last timestamptz,
    PRIMARY KEY (account_id, entity_id)
);
CREATE INDEX play_import_items_entity ON play_import_items (entity_id);
