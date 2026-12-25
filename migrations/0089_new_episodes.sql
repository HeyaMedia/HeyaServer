-- When an account began to follow a show, and when a reading found an episode
-- that the feed did not name before. An episode found later is new to the account.
ALTER TABLE podcast_state ADD COLUMN followed_at timestamptz;
UPDATE podcast_state SET followed_at = now() WHERE subscribed;

-- Null for what was there when the feed was first read.
ALTER TABLE podcast_episodes ADD COLUMN found_at timestamptz;
CREATE INDEX podcast_episodes_found ON podcast_episodes (feed_key, found_at)
    WHERE found_at IS NOT NULL;
