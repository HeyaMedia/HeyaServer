-- Keep each account's sightings separate from device access rules.
CREATE TABLE cast_device_seen (
    account_id uuid NOT NULL REFERENCES accounts ON DELETE CASCADE,
    device_id uuid NOT NULL REFERENCES cast_devices ON DELETE CASCADE,
    seen_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, device_id)
);
CREATE INDEX cast_device_seen_device_idx ON cast_device_seen (device_id);
