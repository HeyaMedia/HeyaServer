-- Keep a secret and its recovery codes with the account.
SET LOCAL lock_timeout = '15s';

CREATE TABLE account_two_step (
    account_id uuid PRIMARY KEY REFERENCES accounts ON DELETE CASCADE,
    sealed text NOT NULL,
    enabled_at timestamptz,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_step bigint
);

CREATE TABLE account_recovery_codes (
    account_id uuid NOT NULL REFERENCES account_two_step ON DELETE CASCADE,
    digest bytea NOT NULL,
    used_at timestamptz,
    PRIMARY KEY (account_id, digest)
);
