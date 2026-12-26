-- What stands inside the English title and description of a mix, for clients in
-- other languages. Both are null for a mix from before, until it is made anew.
SET LOCAL lock_timeout = '15s';

ALTER TABLE music_mix_lists
    -- The genre, mood, decade or artist. A sound has its style and up to two artists.
    ADD COLUMN about text[],
    -- Whether it is there for what the account plays, not for what the library has.
    ADD COLUMN personal boolean;
