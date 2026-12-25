-- People of this server who play the same titles at the same time.
CREATE TABLE rooms (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    -- Who started it. The room outlives a deleted account.
    host_id uuid REFERENCES accounts (id) ON DELETE SET NULL,
    name text NOT NULL CHECK (btrim(name) <> '' AND octet_length(name) <= 400),
    -- SHA-256 of the link's secret. The link itself is shown once.
    link_hash bytea UNIQUE CHECK (octet_length(link_hash) = 32),
    entry_id uuid,
    -- Its place in the queue, to go on from when the title is deleted.
    entry_position integer NOT NULL DEFAULT 0,
    playing boolean NOT NULL DEFAULT false,
    -- The place in the title that holds at place_at, which may lie ahead.
    place_ms bigint NOT NULL DEFAULT 0 CHECK (place_ms >= 0),
    place_at timestamptz NOT NULL DEFAULT now(),
    -- Until when the room waits for members who are not ready.
    waits_until timestamptz,
    -- Grows with each change of the state or the queue.
    revision bigint NOT NULL DEFAULT 1 CHECK (revision > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    empty_since timestamptz
);
CREATE INDEX rooms_host ON rooms (host_id);

CREATE TABLE room_items (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    room_id uuid NOT NULL REFERENCES rooms (id) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position >= 0),
    entity_id uuid NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
    -- The edition that sets the time, as entity_files names it, and its length.
    -- Members play any file of the same edition.
    edition_label text,
    duration_ms bigint NOT NULL CHECK (duration_ms > 0),
    added_by uuid REFERENCES accounts (id) ON DELETE SET NULL,
    added_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (room_id, position) DEFERRABLE INITIALLY DEFERRED,
    UNIQUE (room_id, id)
);
CREATE INDEX room_items_entity ON room_items (entity_id);
ALTER TABLE rooms ADD FOREIGN KEY (id, entry_id)
    REFERENCES room_items (room_id, id) ON DELETE SET NULL (entry_id);
CREATE INDEX rooms_entry ON rooms (entry_id);

CREATE TABLE room_members (
    room_id uuid NOT NULL REFERENCES rooms (id) ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- A removed member comes back only by a new invitation.
    state text NOT NULL CHECK (state IN ('invited', 'here', 'away', 'apart', 'left', 'removed')),
    invited_by uuid REFERENCES accounts (id) ON DELETE SET NULL,
    joined_at timestamptz,
    last_seen_at timestamptz,
    PRIMARY KEY (room_id, account_id)
);
-- An account is in one room at a time.
CREATE UNIQUE INDEX room_members_one_room ON room_members (account_id)
    WHERE state IN ('here', 'away', 'apart');
CREATE INDEX room_members_account ON room_members (account_id);
CREATE INDEX room_members_inviter ON room_members (invited_by);

-- Readiness and place are kept in memory. Only the delay is stored.
CREATE TABLE room_outputs (
    room_id uuid NOT NULL,
    account_id uuid NOT NULL,
    device_id text NOT NULL CHECK (octet_length(device_id) BETWEEN 1 AND 200),
    kind text NOT NULL DEFAULT 'app' CHECK (kind IN ('app', 'cast', 'airplay')),
    delay_ms integer NOT NULL DEFAULT 0 CHECK (delay_ms BETWEEN 0 AND 5000),
    PRIMARY KEY (room_id, account_id, device_id),
    FOREIGN KEY (room_id, account_id)
        REFERENCES room_members (room_id, account_id) ON DELETE CASCADE
);

CREATE TABLE room_messages (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    room_id uuid NOT NULL REFERENCES rooms (id) ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('text', 'reaction', 'action')),
    -- Typed text, the name of a reaction or the code of an action.
    text text NOT NULL CHECK (char_length(text) BETWEEN 1 AND 500),
    -- No reference: a message may outlast its entry.
    entry_id uuid,
    place_ms bigint CHECK (place_ms >= 0),
    sent_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX room_messages_room ON room_messages (room_id, id);
CREATE INDEX room_messages_account ON room_messages (account_id);

-- Whether others may invite the account to a room.
ALTER TABLE accounts ADD COLUMN room_invitations boolean NOT NULL DEFAULT true;
