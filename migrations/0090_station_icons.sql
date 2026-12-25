-- The icon that a radio station's home page names, for stations whose listed
-- picture is missing or broken. The page is read when a client first asks.
CREATE TABLE radio_icons (
    homepage text PRIMARY KEY,
    -- Null when the page names none, or did not answer.
    image_url text,
    -- From then on the page may be read again. Sooner after no answer.
    due_at timestamptz NOT NULL
);
