-- Which CLAP model made a vector. Search by words reads only the present one.
ALTER TABLE sonic_analysis ADD COLUMN clap_version text;
-- The vectors of the older model are few, and are made again.
UPDATE sonic_analysis SET clap_embedding = NULL WHERE clap_embedding IS NOT NULL;
