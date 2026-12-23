-- The newest titles across libraries, without reading every title of each.
CREATE INDEX IF NOT EXISTS entities_newest
    ON entities (kind, added_at DESC, id DESC)
    WHERE available;
CREATE INDEX IF NOT EXISTS entities_newest_releases
    ON entities (release_date DESC NULLS LAST, year DESC NULLS LAST, id)
    WHERE kind = 'album' AND available;
