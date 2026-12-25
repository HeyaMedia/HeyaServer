-- Migration 0092 carried these over to song_lyrics. Nothing has read them since.
DELETE FROM entities_details WHERE key IN ('lyrics_lrclib', 'lyrics_lrclib_result');
