-- What a playlist held on the other side before Heya first wrote it, so that it
-- can be put back. It is of one account and outlives the link and the
-- connection.
CREATE TABLE service_originals (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    server_id uuid NOT NULL REFERENCES service_servers(id) ON DELETE CASCADE,
    remote_id text NOT NULL CHECK (octet_length(remote_id) BETWEEN 1 AND 160),
    name text NOT NULL,
    -- The titles there, in order, and what they were called.
    items text[] NOT NULL,
    titles text[] NOT NULL,
    artists text[] NOT NULL,
    albums text[] NOT NULL,
    taken_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, server_id, remote_id)
);
CREATE INDEX service_originals_server ON service_originals (server_id);
