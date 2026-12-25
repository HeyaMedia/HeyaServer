-- A search for a common word reads only the titles that start with it when
-- those fill the page. The function is the one the search ranks titles with.
-- If it is changed, both indexes must be rebuilt: they keep its old results.
SET LOCAL lock_timeout = '15s';

CREATE OR REPLACE FUNCTION heya_search_squashed(title text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$ SELECT replace(CASE WHEN starts_with(title,'the ') THEN substr(title,5) ELSE title END,' ','') $$;

CREATE INDEX IF NOT EXISTS entities_search_start ON entities
    (kind, heya_search_squashed(search_title) text_pattern_ops) WHERE available;
-- Queries of one or two letters compare titles without dots.
CREATE INDEX IF NOT EXISTS entities_search_start_short ON entities
    (kind, heya_search_squashed(replace(lower(display_title),'.','')) text_pattern_ops) WHERE available;
