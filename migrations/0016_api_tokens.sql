-- A personal API token is a session row that a user made by hand. Its name is
-- in device_name, and a token without an end date expires in the year 9999.
ALTER TABLE account_sessions ADD COLUMN api_token boolean NOT NULL DEFAULT false;
