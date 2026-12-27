-- When the beats of a song were found, for the pace on the page Music analysis,
-- and the songs with a steady beat, whose tempo goes before that of the tags.
-- The server before this one may run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

-- NULL for songs that were measured before this.
ALTER TABLE song_beats ADD COLUMN measured_at timestamptz;
ALTER TABLE song_beats ALTER COLUMN measured_at SET DEFAULT now();

CREATE INDEX song_beats_measured ON song_beats(measured_at);
CREATE INDEX song_beats_steady ON song_beats(file_id) INCLUDE (tempo_bpm)
    WHERE start_beat_ms IS NOT NULL OR end_beat_ms IS NOT NULL;
