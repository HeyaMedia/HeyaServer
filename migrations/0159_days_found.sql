-- 0.1.11 dated titles by the oldest time that a share names for their files,
-- often the day of airing. They go back to the day on which Heya found them,
-- which their ID holds, until a scan knows when the file came. Music is left to
-- its scan, which does the same in short steps. By itself, because the next
-- migration locks a table that every page reads.
UPDATE entities e SET added_at=uuid_extract_timestamp(e.id)
WHERE e.kind IN ('movie','series','season','episode')
  AND e.added_at<uuid_extract_timestamp(e.id)-interval '1 hour';
