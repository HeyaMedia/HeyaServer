-- What an administrator knows about a device that its app does not say. NULL
-- leaves it to the app. A device is what one account calls it in one app, so
-- it keeps this when it signs in again.
CREATE TABLE device_abilities (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    app text NOT NULL,
    device_name text NOT NULL,
    av1 boolean,
    hevc boolean,
    ten_bit boolean,
    hdr boolean,
    dts boolean,
    truehd boolean,
    max_height integer CHECK (max_height IN (480, 720, 1080, 1440, 2160)),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, app, device_name)
);
COMMENT ON COLUMN device_abilities.app IS 'account_sessions.app, or an empty text for Heya''s own apps';
