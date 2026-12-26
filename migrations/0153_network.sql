-- Networks that an administrator named. Without a row of the kind 'home',
-- the private ranges, 100.64.0.0/10 and the server's own networks are home.
-- Without a row of the kind 'proxy', no forwarded address counts.
CREATE TABLE network_ranges (
    kind text NOT NULL CHECK (kind IN ('home', 'proxy')),
    range cidr NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (kind, range)
);

-- Addresses that an administrator added for this server. Those that the server
-- finds itself are not stored.
CREATE TABLE server_addresses (
    url text PRIMARY KEY CHECK (url ~ '^https?://[^/?#@[:space:]]+$' AND length(url) <= 300),
    place text NOT NULL CHECK (place IN ('home', 'outside')),
    created_at timestamptz NOT NULL DEFAULT now()
);
