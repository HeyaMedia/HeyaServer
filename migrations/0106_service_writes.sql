-- A write to the other side that was started and not yet saved: what it is to
-- do, so that the next run finishes exactly that.
CREATE TABLE service_writes (
    link_id uuid PRIMARY KEY REFERENCES list_links(id) ON DELETE CASCADE,
    plan jsonb NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now()
);

-- A write that cannot go on, because the playlist was changed there meanwhile,
-- waits for a person.
ALTER TABLE list_links DROP CONSTRAINT list_links_waiting_check,
    ADD CONSTRAINT list_links_waiting_check
        CHECK (waiting IN ('large_removal', 'empty_answer', 'remote_changed'));
