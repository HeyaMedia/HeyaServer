-- Few entries are unavailable. Searches leave out what is below them by this
-- short list, and need not look up the parents of every hit.
CREATE INDEX IF NOT EXISTS entities_unavailable ON entities (kind, id) WHERE NOT available;
