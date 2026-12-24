-- Music apps prove that they know a password without sending it, so the server
-- must be able to read it. It makes these passwords itself. They are sealed,
-- open the Subsonic API only and are never the password of an account.
CREATE TABLE app_passwords (
    session_id uuid PRIMARY KEY REFERENCES account_sessions(id) ON DELETE CASCADE,
    sealed text NOT NULL CHECK (sealed <> '')
);

-- A sign-in that has ended keeps its row for a while. Its password goes at once,
-- whoever ends it.
CREATE FUNCTION app_password_forget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM app_passwords WHERE session_id = NEW.id;
    RETURN NULL;
END
$$;
CREATE TRIGGER account_sessions_forget_password
    AFTER UPDATE OF revoked_at ON account_sessions FOR EACH ROW
    WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL)
    EXECUTE FUNCTION app_password_forget();
