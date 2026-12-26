-- How many markers of a run came from online services. `detected_count` holds
-- those that were made here.
ALTER TABLE task_runs
    ADD COLUMN online_count bigint NOT NULL DEFAULT 0 CHECK (online_count >= 0);
