-- The tempo counts read the tag of every tagged song. With the value in the
-- index they do not visit 100,000 rows scattered over the table.
CREATE INDEX library_files_details_tempo ON library_files_details (file_id) INCLUDE (value)
    WHERE key = 'probe_music_tag_bpm' AND ordinal = 0 AND octet_length(value) <= 64;
DROP INDEX library_files_details_bpm;
