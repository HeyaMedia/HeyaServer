-- Songs reach a Chromecast as one stream. Where in it the present song began, so
-- that a server that starts finds the place; it can lie before the stream.
SET LOCAL lock_timeout = '15s';
ALTER TABLE cast_playbacks
    ADD COLUMN stream_ms bigint,
    ADD COLUMN dj_mixing boolean NOT NULL DEFAULT false;
