-- Whether an account may show others what it plays, as in Discord. NULL is no
-- choice: an account without an age limit may, one with a limit may not.
-- Administrators always may.
ALTER TABLE accounts ADD COLUMN may_share_playing boolean;
