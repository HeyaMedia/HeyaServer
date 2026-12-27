-- The access to one zone at Cloudflare, with which the server points its domain
-- at itself. At most one row. The token is sealed with the key in the data
-- directory.
CREATE TABLE server_cloudflare (
    only_one boolean PRIMARY KEY DEFAULT true CHECK (only_one),
    zone_id text NOT NULL,
    zone_name text NOT NULL,
    sealed_token text NOT NULL,
    -- The address for home.<domain>, or nothing.
    home_address inet,
    proxied boolean NOT NULL DEFAULT false,
    -- The networks of Cloudflare, whose word about a client counts then.
    proxy_ranges cidr[] NOT NULL DEFAULT '{}',
    -- An administrator allowed it to replace the records that are there, once.
    take_over boolean NOT NULL DEFAULT false,
    -- The public address that heya.media told last.
    address inet,
    next_at timestamptz NOT NULL DEFAULT now(),
    busy_until timestamptz,
    problem text,
    detail text CHECK (length(detail) <= 1000),
    changed_at timestamptz NOT NULL DEFAULT now()
);

-- The records that the server made. It changes and deletes no other ones.
CREATE TABLE server_dns_records (
    name text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('A', 'TXT')),
    zone_id text NOT NULL,
    record_id text NOT NULL,
    content text NOT NULL,
    PRIMARY KEY (name, kind)
);
