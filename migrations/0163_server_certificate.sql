-- The certificate with which the server speaks HTTPS. One row for each way to
-- get one: 'own' is a file that an administrator gave. The key is sealed with
-- the key in the data directory.
CREATE TABLE server_certificates (
    source text PRIMARY KEY CHECK (source IN ('own', 'acme')),
    chain text NOT NULL CHECK (length(chain) <= 200000),
    sealed_key text NOT NULL,
    changed_at timestamptz NOT NULL DEFAULT now()
);
