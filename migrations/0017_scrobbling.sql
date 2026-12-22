-- When a listen needs no further work for ListenBrainz: it was sent, the service
-- rejected it, or it completed before the account connected. Null is waiting.
ALTER TABLE play_events ADD COLUMN scrobbled_at timestamptz;

CREATE INDEX play_events_scrobble ON play_events (account_id, started_at)
    WHERE completed AND scrobbled_at IS NULL;
