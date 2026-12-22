-- Resolve a batch of cast and crew credits by provider ID before expanding their keys.
CREATE INDEX people_external_keys ON people USING gin (external_keys);
