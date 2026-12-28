-- Who may ask for titles that the libraries lack. Administrators always may.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

ALTER TABLE accounts ADD COLUMN may_request boolean NOT NULL DEFAULT false;
