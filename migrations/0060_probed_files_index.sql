-- The background passes over songs ask which files were probed since their
-- last round.
CREATE INDEX library_files_probed ON library_files (probed_at)
    WHERE class = 'primary' AND probed_at IS NOT NULL;
