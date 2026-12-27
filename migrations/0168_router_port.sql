-- A port that Heya opens at the router. One row: what an administrator chose,
-- and in the columns with `made_` what the router has now, so that a server
-- that starts can renew or remove it.
CREATE TABLE router_port (
    only_one boolean PRIMARY KEY DEFAULT true CHECK (only_one),
    enabled boolean NOT NULL DEFAULT false,
    outside_port integer NOT NULL CHECK (outside_port BETWEEN 1 AND 65535),
    -- Null means what the server finds itself.
    inside_address inet,
    inside_port integer CHECK (inside_port BETWEEN 1 AND 65535),
    -- Proves to the router that a renewal comes from the same program.
    nonce bytea NOT NULL CHECK (octet_length(nonce) = 12),
    problem text,
    -- The last try that failed. Heya waits a minute after it.
    tried_at timestamptz,
    made_way text CHECK (made_way IN ('pcp', 'nat_pmp', 'upnp')),
    made_inside_address inet,
    made_inside_port integer,
    -- What was asked for, and what the router gave.
    made_asked_port integer,
    made_outside_port integer,
    made_address inet,
    made_until timestamptz,
    CHECK (num_nulls(made_way, made_inside_address, made_inside_port, made_asked_port,
                     made_outside_port, made_until) IN (0, 6))
);
