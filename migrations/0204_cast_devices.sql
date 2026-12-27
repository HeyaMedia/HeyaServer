-- The Chromecasts that an app reported or an administrator typed, and which
-- accounts may play there. `everyone` stands for all accounts.
CREATE TABLE cast_devices (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    device_key  text NOT NULL UNIQUE,
    name        text NOT NULL,
    model       text NOT NULL,
    address     inet NOT NULL,
    port        integer NOT NULL CHECK (port BETWEEN 1 AND 65535),
    shows_video boolean NOT NULL,
    by_hand     boolean NOT NULL DEFAULT false,
    everyone    boolean NOT NULL DEFAULT true,
    seen_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX cast_devices_address_idx ON cast_devices (address, port);

CREATE TABLE cast_device_accounts (
    device_id  uuid NOT NULL REFERENCES cast_devices ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts ON DELETE CASCADE,
    PRIMARY KEY (device_id, account_id)
);
CREATE INDEX cast_device_accounts_account_idx ON cast_device_accounts (account_id);

-- What a device goes on with after a restart of the server.
ALTER TABLE cast_playbacks
    ADD COLUMN repeats text NOT NULL DEFAULT 'off' CHECK (repeats IN ('off', 'one', 'all')),
    ADD COLUMN audio_track integer,
    ADD COLUMN subtitle_track integer;
