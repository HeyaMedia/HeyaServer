-- The guest DJ that adds songs to an account's queue, and the songs it added.
ALTER TABLE lists
    ADD COLUMN queue_dj text CHECK (queue_dj IN ('echo', 'flow', 'voyage', 'encore', 'spotlight', 'timewarp')),
    ADD CHECK (type = 'queue' OR queue_dj IS NULL);
ALTER TABLE list_items ADD COLUMN queue_dj_added boolean NOT NULL DEFAULT false;
