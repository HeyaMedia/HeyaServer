-- When a file was found to be gone. Its row goes some days later.
ALTER TABLE library_files ADD COLUMN missing_since timestamptz;
UPDATE library_files SET missing_since = now() WHERE status = 'missing';
-- When the folder last answered. The days without it do not count.
ALTER TABLE library_paths ADD COLUMN answered_at timestamptz;
-- What a run of the clean-up did.
ALTER TABLE task_runs
    ADD COLUMN titles bigint CHECK (titles >= 0),
    ADD COLUMN files bigint CHECK (files >= 0),
    ADD COLUMN bytes_freed bigint CHECK (bytes_freed >= 0),
    ADD COLUMN size_before bigint CHECK (size_before >= 0),
    ADD COLUMN size_after bigint CHECK (size_after >= 0);
-- What Heya made for titles that no library has any more, by kind, as last
-- counted.
CREATE TABLE unused_data (
    kind text PRIMARY KEY CHECK (kind <> ''),
    files bigint NOT NULL CHECK (files >= 0),
    bytes bigint NOT NULL CHECK (bytes >= 0),
    counted_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO config (account_id, key, value) VALUES
    (NULL, 'clean_up_schedule', '30 3 * * *'),
    (NULL, 'clean_up_enabled', 'true'),
    (NULL, 'missing_days', '30');
