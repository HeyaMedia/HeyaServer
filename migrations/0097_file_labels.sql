-- The label and publisher tags of a file, readable from the index alone: the
-- "More from <label>" shelf looks them up for every album an account played.
-- The same index was built by hand on the user's database beforehand.
SET LOCAL lock_timeout = '15s';

CREATE INDEX IF NOT EXISTS library_files_labels ON library_files_details (file_id)
    INCLUDE (key, value)
    WHERE key IN ('probe_music_tag_label','probe_music_tag_publisher')
      AND ordinal = 0 AND octet_length(value) <= 1000;
