-- The artists that each album or song record credits. They were a JSON value in
-- entities_details, read once and never again.
CREATE TABLE artist_credit_reads (
    record uuid PRIMARY KEY,
    -- An item that is matched to the record. The credits go with it.
    entity_id uuid NOT NULL REFERENCES entities(id) ON DELETE CASCADE
);
CREATE INDEX artist_credit_reads_entity ON artist_credit_reads (entity_id);
CREATE TABLE artist_credits (
    record uuid NOT NULL REFERENCES artist_credit_reads(record) ON DELETE CASCADE,
    position integer NOT NULL,
    artist_record uuid,
    name text NOT NULL,
    mbid uuid,
    featured boolean NOT NULL,
    PRIMARY KEY (record, position)
);
CREATE INDEX artist_credits_artist ON artist_credits (artist_record)
    WHERE artist_record IS NOT NULL AND NOT featured;

CREATE TEMPORARY TABLE kept_credits ON COMMIT DROP AS
    SELECT DISTINCT ON (record) record, entity_id, credits FROM (
        SELECT (d.value::json->>'record')::uuid AS record, d.entity_id,
               d.value::json->'credits' AS credits
        FROM entities_details d WHERE d.key='artist_credits') k
    ORDER BY record, entity_id;
INSERT INTO artist_credit_reads SELECT record, entity_id FROM kept_credits;
INSERT INTO artist_credits
    SELECT k.record, c.n-1, (c.value->>'record')::uuid, c.value->>'name',
           (c.value->>'mbid')::uuid, (c.value->>'featured')::boolean
    FROM kept_credits k CROSS JOIN LATERAL json_array_elements(k.credits) WITH ORDINALITY c(value, n);
DELETE FROM entities_details WHERE key='artist_credits';
