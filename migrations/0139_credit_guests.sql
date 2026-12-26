-- A name in the credit of songs that nothing proves yet, such as "X" in "N, X"
-- on an album by N. The songs show it as text. It is looked at again when an
-- artist of that name is matched, and after 90 days.
CREATE TABLE credit_guests (
    library_id uuid NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
    -- The whole printed credit and the name in it, both trimmed and lowercase.
    credit text NOT NULL,
    name text NOT NULL,
    -- A matched artist had this name at the last look, and was no proof.
    seen boolean NOT NULL,
    checked_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (library_id, credit, name),
    CHECK (octet_length(credit) + octet_length(name) <= 2000)
);
CREATE INDEX credit_guests_name ON credit_guests (library_id, name) WHERE NOT seen;
CREATE INDEX credit_guests_checked ON credit_guests (checked_at);
