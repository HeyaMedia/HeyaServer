-- Which video indexes were made of a file, so that it is not prepared again
-- once the queue has forgotten the job or the cache has dropped the output.
-- `stamp` names the output format and the content of the file. A file is due
-- when it has no row for the present ones.
CREATE TABLE video_made (
    file_id uuid NOT NULL REFERENCES library_files(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('keyframes', 'trickplay')),
    stamp text NOT NULL,
    -- `failed` is a fault of the file. A share, disk or tool that fails
    -- leaves no row.
    outcome text NOT NULL CHECK (outcome IN ('made', 'failed')),
    at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (file_id, kind)
);
