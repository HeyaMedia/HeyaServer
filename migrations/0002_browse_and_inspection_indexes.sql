-- Bound the time spent waiting for a busy scanner. SQLx applies these together.
SET LOCAL lock_timeout = '5s';

-- Keep the predicates aligned with media_evidence in the library browser.
-- Index only streams carrying the relevant flags, never the full tag text.
CREATE INDEX library_files_details_media_flags
    ON library_files_details (file_id, ordinal)
    WHERE key = 'probe_stream_dv_profile'
       OR (key = 'probe_stream_codec_tag_string' AND value IN ('dvh1', 'dvhe'))
       OR (key = 'probe_stream_hdr10plus' AND value = 'true')
       OR (key IN ('probe_stream_profile', 'probe_stream_tag_title') AND value ILIKE '%atmos%');

CREATE INDEX file_streams_atmos
    ON file_streams (file_id, stream_index)
    WHERE source = 'embedded' AND kind = 'audio' AND title ILIKE '%atmos%';

-- Take the next batch directly in worker order. Rescans use library_files_pending.
CREATE INDEX library_files_inspection_order
    ON library_files (library_path_id, (class = 'sidecar') DESC, retry_count, path)
    WHERE status <> 'missing' AND NOT rescan_needed
      AND (inspection_pending OR verification_needed);
