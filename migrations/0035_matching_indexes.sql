-- MusicBrainz IDs are compared without case. Without this, finding the artists
-- of a release reads an ID of every artist, for each published album.
CREATE INDEX IF NOT EXISTS entities_details_musicbrainz
    ON entities_details (lower(value), entity_id)
    WHERE key = 'musicbrainz';

-- An index on an expression has no statistics until the table is analyzed.
ANALYZE entities_details;

-- Items that show another title than their own, as matched items can. The
-- checks of tagged IDs read only these.
CREATE INDEX IF NOT EXISTS entities_renamed
    ON entities (library_id, kind, parent_id, id)
    WHERE lower(title) <> lower(display_title);

-- Lookups that are under way are few among hundreds of thousands of rows.
CREATE INDEX IF NOT EXISTS entity_metadata_pending
    ON entity_metadata (entity_id)
    WHERE match_state = 'pending';

-- The queues of requested refreshes and of published records, without reading
-- every due lookup to find them.
CREATE INDEX IF NOT EXISTS entity_metadata_refresh_due
    ON entity_metadata (next_retry_at, entity_id)
    WHERE refresh_request_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS entity_metadata_document_due
    ON entity_metadata (next_retry_at, entity_id)
    WHERE document_key IS NOT NULL;
