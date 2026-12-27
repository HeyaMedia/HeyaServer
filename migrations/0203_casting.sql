-- What a Chromecast plays for an account, so that the server finds the device
-- again after a restart. The row goes when the device stops.
SET LOCAL lock_timeout = '15s';

CREATE TABLE cast_playbacks (
    session_id uuid PRIMARY KEY REFERENCES account_sessions(id) ON DELETE CASCADE,
    device_key text NOT NULL CHECK (length(device_key) BETWEEN 1 AND 200),
    model text NOT NULL,
    address inet NOT NULL,
    port integer NOT NULL CHECK (port BETWEEN 1 AND 65535),
    shows_video boolean NOT NULL,
    server_url text NOT NULL,
    app_session text NOT NULL,
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE,
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    playback_id uuid NOT NULL,
    is_video boolean NOT NULL,
    start_ms bigint NOT NULL DEFAULT 0 CHECK (start_ms >= 0),
    duration_ms bigint CHECK (duration_ms >= 0),
    play_id uuid NOT NULL,
    started_at timestamptz NOT NULL
);

CREATE INDEX cast_playbacks_entity ON cast_playbacks (entity_id);
CREATE INDEX cast_playbacks_file ON cast_playbacks (file_id);
