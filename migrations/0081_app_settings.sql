-- What other apps keep for an account through the Jellyfin API, such as the
-- order of a library. The names and values are the app's own text.
CREATE TABLE app_settings (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    app text NOT NULL CHECK (char_length(app) <= 100),
    page text NOT NULL CHECK (char_length(page) <= 100),
    key text NOT NULL CHECK (char_length(key) <= 200),
    value text NOT NULL CHECK (char_length(value) <= 4000),
    PRIMARY KEY (account_id, app, page, key)
);
