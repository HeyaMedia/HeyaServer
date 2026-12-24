-- A random place in one kind of a library, for the pictures of its card.
CREATE INDEX IF NOT EXISTS entities_by_id ON entities (library_id, kind, id) WHERE available;
