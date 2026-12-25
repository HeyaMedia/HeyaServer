-- no-transaction
-- The tempo is read from file_tempo now. Dropped without stopping anyone.
DROP INDEX CONCURRENTLY IF EXISTS library_files_details_tempo;
