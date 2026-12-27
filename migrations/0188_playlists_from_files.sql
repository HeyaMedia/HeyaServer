SET LOCAL lock_timeout = '15s';

-- A playlist that came from an uploaded file keeps its entries like a linked
-- one, so that missing songs take their places when they arrive.
ALTER TABLE service_connections DROP CONSTRAINT service_connections_service_check,
    ADD CONSTRAINT service_connections_service_check
        CHECK (service IN ('plex', 'listenbrainz', 'file'));
