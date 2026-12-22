-- Each song keeps a histogram of its EBU R128 gating blocks, and each album the
-- level of all its songs together with a key over the files it was made from.
ALTER TABLE sonic_analysis ADD COLUMN loudness_blocks integer[];
ALTER TABLE music_albums
    ADD COLUMN loudness_lufs real,
    ADD COLUMN true_peak_dbtp real,
    ADD COLUMN loudness_key text;
