-- What an account may do beyond the libraries it was given. Every default
-- leaves the accounts that exist as they are. NULL in a limit means no limit.
ALTER TABLE accounts
    ADD COLUMN all_libraries boolean NOT NULL DEFAULT false,
    ADD COLUMN max_video_height integer CHECK (max_video_height > 0),
    ADD COLUMN max_video_kbps integer CHECK (max_video_kbps > 0),
    ADD COLUMN max_music_kbps integer CHECK (max_music_kbps > 0),
    ADD COLUMN may_convert_video boolean NOT NULL DEFAULT true,
    ADD COLUMN max_streams integer CHECK (max_streams > 0),
    ADD COLUMN may_download boolean NOT NULL DEFAULT true,
    ADD COLUMN may_edit_metadata boolean NOT NULL DEFAULT false,
    ADD COLUMN may_see_activity boolean NOT NULL DEFAULT false,
    ADD COLUMN max_age smallint CHECK (max_age >= 0),
    ADD COLUMN show_unrated boolean NOT NULL DEFAULT false,
    -- An administrator could lift its own limit, so it cannot have one.
    ADD CONSTRAINT accounts_admin_unlimited CHECK (NOT is_admin OR (
        max_video_height IS NULL AND max_video_kbps IS NULL AND max_music_kbps IS NULL
        AND may_convert_video AND max_streams IS NULL AND may_download AND max_age IS NULL)),
    -- An account with an age limit could otherwise change a rating and lift it.
    ADD CONSTRAINT accounts_limited_no_editing CHECK (max_age IS NULL OR NOT may_edit_metadata);
