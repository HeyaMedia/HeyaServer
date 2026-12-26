-- no-transaction
-- Statistics ask for the name of every artist a listener may see, to match what
-- was heard elsewhere. This answers alone, without a read of each row.
CREATE INDEX CONCURRENTLY IF NOT EXISTS entities_artist_names ON entities(library_id,id)
    INCLUDE (display_title,min_age) WHERE kind='artist' AND available;
