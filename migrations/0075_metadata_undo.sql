-- What an accepted match changed, so that it can be taken back. One row for
-- the chosen item (entity_id = root_id) and one for each item that the choice
-- can change, with its entity_metadata row as it was before.
CREATE TABLE metadata_undo (
    batch_id uuid NOT NULL,
    root_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    -- Who accepted: an account, or a rule of the matcher by its name. A
    -- deleted account leaves neither.
    account_id uuid REFERENCES accounts(id) ON DELETE SET NULL,
    rule text,
    accepted_at timestamptz NOT NULL DEFAULT now(),
    undone_at timestamptz,
    choice_key text NOT NULL,
    had_row boolean NOT NULL,
    match_state text,
    provider_entity_key uuid,
    language text,
    refreshed_at timestamptz,
    attempts integer,
    next_retry_at timestamptz,
    last_error text,
    review_choice_key text,
    dismissed_fingerprint text,
    document_key text,
    lookup_request_key uuid,
    refresh_request_key uuid,
    evidence_fingerprint text,
    review_group text,
    review_group_key uuid,
    PRIMARY KEY (batch_id, root_id, entity_id),
    CHECK (num_nonnulls(account_id, rule) <= 1)
);

CREATE INDEX metadata_undo_accepted ON metadata_undo (accepted_at);
CREATE INDEX metadata_undo_root ON metadata_undo (root_id);
CREATE INDEX metadata_undo_entity ON metadata_undo (entity_id);
CREATE INDEX metadata_undo_account ON metadata_undo (account_id) WHERE account_id IS NOT NULL;
