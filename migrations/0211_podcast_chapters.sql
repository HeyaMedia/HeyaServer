-- Chapters of podcast episodes, read when somebody opens an episode.
SET LOCAL lock_timeout = '15s';

ALTER TABLE podcast_episodes
    -- The file with the chapters, when the feed names one.
    ADD COLUMN chapters_url text,
    -- When the chapters were read. Null again when the feed changes the episode.
    ADD COLUMN chapters_at timestamptz;

CREATE TABLE podcast_chapters (
    episode_id uuid NOT NULL REFERENCES podcast_episodes ON DELETE CASCADE,
    start_ms   integer NOT NULL CHECK (start_ms >= 0),
    title      text NOT NULL,
    PRIMARY KEY (episode_id, start_ms)
);
