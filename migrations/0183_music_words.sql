-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- A search for one or two letters finds the words of a name that begin with
-- them. For artists it compared the names of all artists and albums. The
-- expression is that of `Terms::matches` for a short query.
CREATE INDEX entities_music_words ON entities
    USING gin ((' ' || replace(lower(display_title), '.', '')) gin_trgm_ops)
    WHERE available AND kind IN ('artist', 'album');
