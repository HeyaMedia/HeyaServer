-- Every search of a GIN index also reads its pending list, which made each
-- lookup of credited people take tens of milliseconds instead of under one.
ALTER INDEX people_external_keys SET (fastupdate = off);
SELECT gin_clean_pending_list('people_external_keys');

-- Hand assignments are a few rows among millions of file details. Finding a
-- library's latest move read the details of every file.
CREATE INDEX library_files_details_assigned ON library_files_details (file_id)
    WHERE key = 'assigned';
