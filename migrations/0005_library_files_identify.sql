CREATE INDEX library_files_identify ON library_files (library_path_id,id)
    WHERE class='primary' AND status='ok' AND inspection_pending
      AND NOT rescan_needed AND probed_at IS NULL AND last_error IS NULL;
