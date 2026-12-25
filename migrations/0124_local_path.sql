-- Where this computer also reaches the folder as a local one. The path of the
-- folder stays its identity; files are only read from here.
ALTER TABLE library_paths
    ADD COLUMN local_path text CHECK (octet_length(local_path) BETWEEN 1 AND 4096);
