-- The Home banner's fallback: the best rated movies and episodes.
CREATE INDEX IF NOT EXISTS entities_playable_rating
    ON entities (rating DESC NULLS LAST, year DESC NULLS LAST, id)
    WHERE available AND kind IN ('movie', 'episode');
