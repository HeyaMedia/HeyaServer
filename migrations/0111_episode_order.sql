-- A show keeps the numbers of its files if an administrator says so.
ALTER TABLE tv_series ADD COLUMN order_choice text CHECK (order_choice IN ('files'));

-- TVDB's place of an episode that another order shows elsewhere.
ALTER TABLE tv_episodes
    ADD COLUMN tvdb_season integer CHECK (tvdb_season >= 0),
    ADD COLUMN tvdb_number integer CHECK (tvdb_number >= 0),
    ADD CONSTRAINT tv_episodes_tvdb CHECK ((tvdb_season IS NULL) = (tvdb_number IS NULL));

-- The number of an episode at TVDB, wherever Heya shows it. Whoever asks
-- another service about an episode reads it here.
CREATE VIEW tvdb_episodes AS
SELECT t.id, coalesce(t.tvdb_season, s.season_number) AS season,
    coalesce(t.tvdb_number, t.episode_number) AS number
FROM tv_episodes t
JOIN entities e ON e.id = t.id
JOIN tv_seasons s ON s.id = e.parent_id;
