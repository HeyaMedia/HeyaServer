-- The rules of a smart playlist. Its songs are picked on each read, so it has no items.
ALTER TABLE lists
    ADD COLUMN rules jsonb CHECK (jsonb_typeof(rules) = 'object'),
    ADD CHECK (type = 'playlist' OR rules IS NULL);
