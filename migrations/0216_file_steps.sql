-- One list of what was done to each file: a row for a file and a step, such as a
-- model or a measurement. It alone says what a file still needs. The results
-- stay in tables of their own. For now it has the steps of music.
-- The references lock library_files for a moment. The server before this one may
-- run. Give up rather than hold its writers up.
SET LOCAL lock_timeout = '15s';

CREATE TABLE file_steps (
    file_id     uuid NOT NULL REFERENCES library_files ON DELETE CASCADE,
    -- The name in the code, such as beats.
    step        text NOT NULL CHECK (step <> ''),
    -- The version of the model or the rule.
    version     text NOT NULL CHECK (version <> ''),
    -- The content of the file that was looked at. Another one needs all again.
    stamp       text NOT NULL,
    -- nothing: it looked, and there is none, such as no steady beat.
    -- unfit: too short, silent or damaged for it. failed: tried again later.
    -- waiting: another server was asked and has not answered yet.
    state       text NOT NULL CHECK (state IN ('done', 'nothing', 'unfit', 'failed', 'waiting')),
    -- The rest is for failed and waiting ones: how often it was tried, when to
    -- try again, why it failed, and the request that has no answer yet.
    tries       integer NOT NULL DEFAULT 0 CHECK (tries >= 0),
    retry_at    timestamptz,
    reason      text,
    request_key uuid,
    -- NULL where the tables from before this one do not say it.
    done_at     timestamptz,
    PRIMARY KEY (file_id, step)
);
-- The pace of the last hour. New rows lie together, so this stays small.
CREATE INDEX file_steps_done ON file_steps USING brin (done_at) WITH (autosummarize = on);
CREATE INDEX file_steps_retry ON file_steps (step, retry_at) WHERE retry_at IS NOT NULL;
-- The last answer of a server on the network.
CREATE INDEX file_steps_asked ON file_steps (done_at DESC) WHERE step = 'acoustid' AND done_at IS NOT NULL;

-- The version of a step whose results are in use, where results of two versions
-- cannot be compared. The next version is taken into use when it is through.
CREATE TABLE file_step_versions (
    step    text PRIMARY KEY,
    version text NOT NULL,
    since   timestamptz NOT NULL DEFAULT now()
);

-- How far the list is filled from the tables of before, by the ID of the file.
-- A server without music has nothing to fill.
CREATE TABLE file_steps_fill (
    only_one  boolean PRIMARY KEY DEFAULT true CHECK (only_one),
    filled_to uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
    done_at   timestamptz
);
INSERT INTO file_steps_fill(done_at)
    SELECT CASE WHEN NOT EXISTS (SELECT FROM sonic_analysis)
        AND NOT EXISTS (SELECT FROM unmeasured_songs) THEN now() END;

-- The server writes these no more. The one before it reads them.
ALTER TABLE sonic_analysis ALTER COLUMN model_version SET DEFAULT 'measurements-v1';
ALTER TABLE song_edges ALTER COLUMN version SET DEFAULT 1;
ALTER TABLE song_beats ALTER COLUMN version SET DEFAULT 1;
ALTER TABLE unmeasured_songs ALTER COLUMN parts SET DEFAULT '{}';
