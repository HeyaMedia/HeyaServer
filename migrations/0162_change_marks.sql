-- One counter for each account and one, without an account, for the
-- administration. Every change that the server tells its clients counts here in
-- the same transaction, so that a client that was away can compare: the
-- counters hold across a restart and are the same for every server.
CREATE TABLE change_marks (
    account_id uuid REFERENCES accounts(id) ON DELETE CASCADE,
    -- Only grows.
    revision bigint NOT NULL DEFAULT 1,
    UNIQUE NULLS NOT DISTINCT (account_id)
);
