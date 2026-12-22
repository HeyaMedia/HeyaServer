-- Automatic fingerprint lookups for tracks that did not match.
-- The lookup state belongs to one file version. The stamp is the content stamp
-- that the other columns describe. An outcome means the answer is final.
ALTER TABLE sonic_analysis
    ADD COLUMN acoustid_stamp text,
    ADD COLUMN acoustid_outcome text CHECK (acoustid_outcome IN ('matched','review','no_match')),
    ADD COLUMN acoustid_key uuid,
    ADD COLUMN acoustid_attempts integer NOT NULL DEFAULT 0 CHECK (acoustid_attempts >= 0),
    ADD COLUMN acoustid_retry_at timestamptz,
    ADD COLUMN acoustid_checked_at timestamptz,
    ADD COLUMN acoustid_error text;

CREATE INDEX sonic_analysis_acoustid_checked ON sonic_analysis (acoustid_checked_at DESC)
    WHERE acoustid_checked_at IS NOT NULL;
CREATE INDEX sonic_analysis_acoustid_retry ON sonic_analysis (acoustid_retry_at)
    WHERE acoustid_retry_at IS NOT NULL;

-- Why a fingerprint bound a record, and which receipt holds review candidates.
ALTER TABLE entity_metadata
    ADD COLUMN acoustid_entity uuid,
    ADD COLUMN acoustid_receipt uuid,
    ADD COLUMN acoustid_score real CHECK (acoustid_score BETWEEN 0 AND 1),
    ADD COLUMN acoustid_delta_ms integer CHECK (acoustid_delta_ms >= 0),
    ADD COLUMN acoustid_agreed text[],
    ADD COLUMN acoustid_alternatives integer CHECK (acoustid_alternatives >= 0);
