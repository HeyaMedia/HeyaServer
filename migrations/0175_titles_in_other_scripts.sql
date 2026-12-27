-- no-transaction
-- The songs and albums whose title is not in Latin letters: one of fifty. Only
-- they get names in another script. The query for them repeats this condition.
CREATE INDEX CONCURRENTLY IF NOT EXISTS entities_foreign_titles ON entities (id)
    WHERE kind IN ('track', 'album') AND available
      AND display_title ~ '[^\u0001-\u024f\u2000-\u206f]';
