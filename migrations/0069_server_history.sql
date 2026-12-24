-- The load of the server over time, for charts. One row a minute for a day,
-- one for 15 minutes for a week and one an hour for a month. A time when the
-- server was off has no row.
CREATE TABLE server_history (
    step_minutes smallint NOT NULL CHECK (step_minutes IN (1, 15, 60)),
    at timestamptz NOT NULL,
    cpu_percent real NOT NULL,
    memory_used_bytes bigint NOT NULL,
    memory_total_bytes bigint NOT NULL,
    network_in_rate bigint NOT NULL,
    network_out_rate bigint NOT NULL,
    disk_read_rate bigint NOT NULL,
    disk_write_rate bigint NOT NULL,
    streams smallint NOT NULL,
    conversions smallint NOT NULL,
    requests bigint NOT NULL,
    -- How many answers took each step of time, as http/traffic.rs counts them.
    answer_steps integer[] NOT NULL CHECK (cardinality(answer_steps) = 36),
    PRIMARY KEY (step_minutes, at)
);

-- Finished jobs by hour and queue, for a week. The job table drops completed
-- jobs after a day.
CREATE TABLE server_job_hours (
    hour timestamptz NOT NULL,
    queue text NOT NULL,
    done integer NOT NULL,
    failed integer NOT NULL,
    PRIMARY KEY (hour, queue)
);
