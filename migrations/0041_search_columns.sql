-- Search compares and ranks titles without case, accents and punctuation.
-- Working that out for each hit took longer than finding the hits, so it is
-- stored. PostgreSQL keeps generated columns up to date by itself.
DROP INDEX IF EXISTS entities_search_title;
DROP INDEX IF EXISTS entities_search_loose;
DROP INDEX IF EXISTS people_search_name;

ALTER TABLE entities
    ADD COLUMN search_title text GENERATED ALWAYS AS (heya_search_title(display_title)) STORED,
    ADD COLUMN search_loose text GENERATED ALWAYS AS (heya_search_loose(search_terms)) STORED;
ALTER TABLE people
    ADD COLUMN search_name text GENERATED ALWAYS AS (heya_search_title(name)) STORED;

CREATE INDEX entities_search_title ON entities USING gin (search_title gin_trgm_ops) WHERE available;
CREATE INDEX entities_search_loose ON entities USING gin (search_loose gin_trgm_ops) WHERE available;
CREATE INDEX people_search_name ON people USING gin (search_name gin_trgm_ops);
ANALYZE entities;
ANALYZE people;
