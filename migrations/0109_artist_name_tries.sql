-- When a search for this name got no answer, so that it waits its turn again.
ALTER TABLE music_artist_names ADD tried_at timestamptz;
