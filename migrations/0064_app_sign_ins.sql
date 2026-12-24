-- The compatible API that a sign-in belongs to. NULL is Heya's own.
ALTER TABLE account_sessions
    ADD COLUMN app text CHECK (app IN ('jellyfin', 'subsonic')),
    ADD CONSTRAINT account_sessions_app_is_no_token CHECK (app IS NULL OR NOT api_token);
