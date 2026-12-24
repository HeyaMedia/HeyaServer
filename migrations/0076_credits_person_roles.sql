-- no-transaction
-- A search for people goes from the few who match to their credits. With the
-- role in the index, that reads no page of the table.
CREATE INDEX CONCURRENTLY IF NOT EXISTS credits_person_roles ON credits (person_id, entity_id) INCLUDE (role);
