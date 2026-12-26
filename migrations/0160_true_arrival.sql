-- When a file came to the storage. Scans fill it in. Nothing reads `created_at`
-- of 0155 any more. It stays while a server of 0.1.11 can still write it.
ALTER TABLE library_files ADD COLUMN arrived_at timestamptz;
