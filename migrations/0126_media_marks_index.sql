-- no-transaction
-- The Dolby Vision, HDR10+ and Atmos marks of files, now with every codec tag
-- that marks Dolby Vision (`dolby_vision_tags!`). A partial index serves only a
-- query that names no more than it holds. The old index goes in a later
-- migration, because a server that still runs needs it.
CREATE INDEX CONCURRENTLY library_files_details_media_marks
    ON library_files_details (file_id, ordinal)
    WHERE key = 'probe_stream_dv_profile'
       OR (key = 'probe_stream_codec_tag_string' AND value IN ('dvh1','dvhe','dva1','dvav'))
       OR (key = 'probe_stream_hdr10plus' AND value = 'true')
       OR (key IN ('probe_stream_profile','probe_stream_tag_title') AND value ILIKE '%atmos%');
