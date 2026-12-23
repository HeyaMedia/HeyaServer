-- Which titles have a country, a studio or a MusicBrainz ID is asked for a
-- whole library. The primary key starts with the title.
CREATE INDEX IF NOT EXISTS entities_details_key
    ON entities_details (key, entity_id);

-- Album artists whose files disagree with the matched artist.
CREATE INDEX IF NOT EXISTS library_files_details_album_artist_ids
    ON library_files_details (file_id) INCLUDE (value)
    WHERE key = 'probe_music_tag_musicbrainz_albumartistid';
