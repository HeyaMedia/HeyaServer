-- Enforce the wider lists on new writes. Check existing rows separately so
-- the scan of entities does not hold an exclusive lock.
SET LOCAL lock_timeout = '15s';

ALTER TABLE libraries
    DROP CONSTRAINT libraries_kind_check,
    ADD CONSTRAINT libraries_kind_check CHECK (kind IN (
        'movies', 'tv', 'anime', 'music', 'books', 'audiobooks', 'music_videos'
    )) NOT VALID;

ALTER TABLE entities
    DROP CONSTRAINT entities_kind_check,
    ADD CONSTRAINT entities_kind_check CHECK (kind IN (
        'movie', 'series', 'season', 'episode', 'artist', 'album', 'track',
        'book', 'audiobook', 'music_video'
    )) NOT VALID;
