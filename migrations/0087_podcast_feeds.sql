-- Podcast feeds and their episodes, as the feeds describe them. They were in
-- compressed files before. A background task reads each followed feed again.
CREATE TABLE podcast_feeds (
    -- The same key as in podcast_state: the digest of the address.
    feed_key text PRIMARY KEY,
    feed_url text NOT NULL,
    title text NOT NULL,
    publisher text NOT NULL DEFAULT '',
    summary text NOT NULL DEFAULT '',
    website text,
    image_url text,
    language text,
    categories text[] NOT NULL DEFAULT '{}',
    -- What the feed says of itself. Null when it says nothing.
    explicit boolean,
    -- When the feed last answered, and when all of its episodes were read. A
    -- usual reading takes only the newest.
    checked_at timestamptz,
    whole_at timestamptz,
    due_at timestamptz NOT NULL DEFAULT now(),
    failures smallint NOT NULL DEFAULT 0
);
CREATE INDEX podcast_feeds_due ON podcast_feeds (due_at);

CREATE TABLE podcast_episodes (
    -- Made from the two keys, so an episode keeps its ID.
    id uuid PRIMARY KEY,
    feed_key text NOT NULL REFERENCES podcast_feeds(feed_key) ON DELETE CASCADE,
    episode_key text NOT NULL,
    title text NOT NULL,
    summary text NOT NULL DEFAULT '',
    published_at timestamptz,
    duration_seconds integer,
    audio_url text NOT NULL,
    explicit boolean,
    UNIQUE (feed_key, episode_key)
);
CREATE INDEX podcast_episodes_newest
    ON podcast_episodes (feed_key, published_at DESC NULLS LAST, id);
-- Words in the episodes of every show at once.
CREATE INDEX podcast_episodes_words
    ON podcast_episodes USING gin ((title || ' ' || summary) gin_trgm_ops);

-- What an account may hear: 0 only what says that it is clean, 1 also what says
-- nothing, 2 everything. An account with an age limit never gets explicit ones.
CREATE FUNCTION podcast_ceiling(account uuid) RETURNS integer
LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN a.max_age IS NULL THEN 2 WHEN a.show_unrated THEN 1 ELSE 0 END
    FROM accounts a WHERE a.id = account
$$;
