-- The place of a pinned playlist among the pinned ones, and a cover that its
-- owner uploaded. Only playlists have either.
ALTER TABLE lists
    ADD COLUMN pin_position integer CHECK (pin_position >= 0),
    ADD COLUMN cover text CHECK (cover LIKE 'upload:%'),
    ADD CHECK (type = 'playlist' OR (pin_position IS NULL AND cover IS NULL));
