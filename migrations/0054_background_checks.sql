-- What the background checks have done, so that a restart goes on with the rest.
CREATE TABLE background_checks (
    job text NOT NULL,
    entity_id uuid NOT NULL REFERENCES entities (id) ON DELETE CASCADE,
    -- What the item looked like. A check runs again when this changed.
    state text NOT NULL,
    due_at timestamptz NOT NULL,
    -- Seconds between this check and the next.
    waited bigint NOT NULL,
    PRIMARY KEY (job, entity_id)
);
CREATE INDEX background_checks_entity ON background_checks (entity_id);
CREATE INDEX background_checks_due ON background_checks (job, due_at);
INSERT INTO background_checks
SELECT 'joint_artists:2', entity_id, '', to_timestamp(split_part(value, ' ', 2)::bigint),
       split_part(value, ' ', 3)::bigint
FROM entities_details WHERE key = 'joint_check' AND value LIKE '2 %';
INSERT INTO background_checks
SELECT 'tagged_ids', entity_id, value, now() + interval '30 days', 2592000
FROM entities_details WHERE key = 'tag_check';
DELETE FROM entities_details WHERE key IN ('joint_check', 'tag_check');
