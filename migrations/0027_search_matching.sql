-- Search ignores punctuation inside words, so that "spiderman" finds
-- "Spider-Man" and "acdc" finds "AC/DC", and looks for close spellings in titles
-- and names. Matching takes text that heya_search_fold has folded. The list of
-- characters must stay the same as the one the server removes from a query.
CREATE FUNCTION heya_search_loose(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(replace(
        input_text, '-', ''), '.', ''), '''', ''), '’', ''), '/', ''), '‐', ''), ':', ''), ',', ''),
        '!', ''), '?', ''), '*', '');

-- A title or name as search compares it. Folding normalizes Unicode, which
-- ASCII text does not need.
CREATE FUNCTION heya_search_title(input_text text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN heya_search_loose(CASE WHEN octet_length(input_text) = length(input_text)
        THEN lower(input_text) ELSE heya_search_fold(input_text) END);

CREATE INDEX entities_search_loose ON entities
    USING gin (heya_search_loose(search_terms) gin_trgm_ops) WHERE available;
CREATE INDEX entities_search_title ON entities
    USING gin (heya_search_title(display_title) gin_trgm_ops) WHERE available;
CREATE INDEX people_search_name ON people
    USING gin (heya_search_title(name) gin_trgm_ops);

ANALYZE entities;
ANALYZE people;
