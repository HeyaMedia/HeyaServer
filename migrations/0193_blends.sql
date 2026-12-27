-- Mixes of two accounts. Without `agreed_at` one has asked and the other has
-- not answered.
SET LOCAL lock_timeout = '15s';

CREATE TABLE music_blends (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    asked_by uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    asked uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    agreed_at timestamptz,
    CHECK (asked_by <> asked)
);
-- One for each two accounts, whoever asked.
CREATE UNIQUE INDEX music_blends_pair ON music_blends (least(asked_by, asked), greatest(asked_by, asked));
CREATE INDEX music_blends_asked_by ON music_blends (asked_by);
CREATE INDEX music_blends_asked ON music_blends (asked);
