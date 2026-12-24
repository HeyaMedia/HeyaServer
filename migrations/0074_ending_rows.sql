-- no-transaction
-- What was read of how a song ends is a few thousand rows among millions. The
-- cleanup of those that left the list of short songs starts from them.
CREATE INDEX CONCURRENTLY library_files_details_endings ON library_files_details (file_id)
    WHERE key IN ('ending','ending_failed');
