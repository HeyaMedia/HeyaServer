-- The server before this one may run. Give up rather than hold its sign-ins up.
SET LOCAL lock_timeout = '15s';

-- A personal token that may read and change nothing, and what the last app that
-- used MCP with a token calls itself.
ALTER TABLE account_sessions
    ADD COLUMN read_only boolean NOT NULL DEFAULT false,
    ADD COLUMN used_by text CHECK (length(used_by) BETWEEN 1 AND 80),
    ADD CONSTRAINT account_sessions_read_only_is_a_token CHECK (api_token OR NOT read_only);

-- Whether AI apps may use the server as this account: what the administrator
-- allows, and what the account itself wants.
ALTER TABLE accounts
    ADD COLUMN may_use_mcp boolean NOT NULL DEFAULT true,
    ADD COLUMN mcp_off boolean NOT NULL DEFAULT false;
