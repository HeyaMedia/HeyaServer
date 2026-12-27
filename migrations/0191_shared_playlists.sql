-- Playlists that several accounts of the server open and change.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- Whom the owner of a playlist lets in. The owner has no row. Each sees only
-- the songs of its own libraries.
CREATE TABLE list_members (
    list_id uuid NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    -- Add, remove and sort songs, and change the name, the picture and the text.
    may_change boolean NOT NULL DEFAULT false,
    -- The place among the pinned playlists of this account.
    pin_position integer CHECK (pin_position >= 0),
    added_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (list_id, account_id)
);
CREATE INDEX list_members_account ON list_members (account_id);

-- The songs that somebody other than the owner added. Beside the items and not
-- in them, because an edit and each sync with another service write those anew.
CREATE TABLE list_additions (
    list_id uuid NOT NULL REFERENCES lists (id) ON DELETE CASCADE,
    entity_id uuid NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    PRIMARY KEY (list_id, entity_id)
);
CREATE INDEX list_additions_entity ON list_additions (entity_id);
CREATE INDEX list_additions_account ON list_additions (account_id);
