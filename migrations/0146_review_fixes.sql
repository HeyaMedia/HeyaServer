-- "Fix it as best you can" for the matches of a library. A run first looks at
-- every title that waits and writes down what it would do. Only a second word
-- of an administrator carries that out. `metadata_undo` holds the way back,
-- with the run as its batch.
CREATE TABLE review_fixes (
    id uuid PRIMARY KEY,
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    -- Null for titles of every kind.
    kind text,
    account_id uuid REFERENCES accounts(id) ON DELETE SET NULL,
    state text NOT NULL CHECK (state IN ('looking','found','fixing','done','cancelled')),
    paused boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);
CREATE INDEX review_fixes_library ON review_fixes (library_id, created_at DESC);
-- One at a time for a library.
CREATE UNIQUE INDEX review_fixes_open ON review_fixes (library_id)
    WHERE state IN ('looking','fixing');

CREATE TABLE review_fix_items (
    fix_id uuid NOT NULL REFERENCES review_fixes(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    -- The lookup whose candidates were looked at. Null for a title that has a
    -- record already, where only the edition is in doubt.
    lookup_request_key uuid,
    -- What speaks for the record, or else why the title is left alone. Both are
    -- null until the run has looked at it.
    rule text,
    reason text,
    record_id uuid,
    record_title text,
    record_artist text,
    record_year integer,
    -- fixed, changed (a person or a lookup was first) or failed.
    result text,
    PRIMARY KEY (fix_id, entity_id),
    CHECK (num_nonnulls(rule, reason) <= 1)
);
CREATE INDEX review_fix_items_entity ON review_fix_items (entity_id);
CREATE INDEX review_fix_items_todo ON review_fix_items (fix_id, entity_id)
    WHERE result IS NULL AND reason IS NULL;
