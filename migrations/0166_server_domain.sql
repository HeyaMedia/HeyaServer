-- The own domain of the server, for which Let's Encrypt gives a certificate.
-- At most one row. The key of the account there is sealed with the key in the
-- data directory.
CREATE TABLE server_domain (
    only_one boolean PRIMARY KEY DEFAULT true CHECK (only_one),
    name text NOT NULL CHECK (length(name) BETWEEN 3 AND 253),
    directory text,
    sealed_account text,
    -- What the answer to a running check has to hold.
    proof bytea CHECK (length(proof) = 32),
    next_at timestamptz NOT NULL DEFAULT now(),
    -- One process at a time orders. After this moment another one may.
    busy_until timestamptz,
    failures integer NOT NULL DEFAULT 0,
    problem text,
    detail text CHECK (length(detail) <= 1000),
    changed_at timestamptz NOT NULL DEFAULT now()
);
