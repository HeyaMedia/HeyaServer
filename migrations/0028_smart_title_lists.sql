-- Smart and pinned lists of movies and series. Covers stay with playlists.
ALTER TABLE lists
    DROP CONSTRAINT lists_check7,
    DROP CONSTRAINT lists_check8,
    ADD CONSTRAINT lists_rules_type CHECK (type IN ('playlist','list') OR rules IS NULL),
    ADD CONSTRAINT lists_pin_type CHECK (type IN ('playlist','list') OR pin_position IS NULL),
    ADD CONSTRAINT lists_cover_type CHECK (type = 'playlist' OR cover IS NULL);
