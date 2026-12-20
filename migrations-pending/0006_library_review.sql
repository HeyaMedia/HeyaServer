-- Requires 0002. Decisions and evidence are local to the media server.
-- Deferred workers can resume only on the root that produced the inventory.
CREATE TABLE library_smb_proof (
    library_id uuid PRIMARY KEY REFERENCES library(id) ON DELETE CASCADE,
    identity_hash bytea NOT NULL
);

CREATE TABLE library_maintenance (
    library_id uuid PRIMARY KEY REFERENCES library(id) ON DELETE CASCADE,
    version uuid NOT NULL DEFAULT gen_random_uuid(),
    artwork boolean NOT NULL DEFAULT false,
    cast_members boolean NOT NULL DEFAULT false,
    ratings boolean NOT NULL DEFAULT false,
    missing_episodes boolean NOT NULL DEFAULT false,
    after_id uuid,
    next_batch timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX library_maintenance_due ON library_maintenance(next_batch,library_id)
    WHERE artwork OR cast_members OR ratings OR missing_episodes;
CREATE INDEX library_maintenance_page ON media_item(library_id,id) WHERE available;
CREATE INDEX library_review_titles ON media_item(library_id,kind,lower(title),year,id) WHERE available;

CREATE TABLE library_review_event (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    item_id uuid NOT NULL REFERENCES media_item(id) ON DELETE CASCADE,
    operation text NOT NULL,
    occurred_at timestamptz NOT NULL DEFAULT now(),
    evidence jsonb NOT NULL,
    original jsonb,
    choices jsonb,
    previous_edits jsonb,
    previous_entity uuid
);
CREATE INDEX library_review_latest ON library_review_event(item_id,seq DESC);

-- Keep expired and superseded proposals for local review. A receipt token
-- must not become a reusable choice once the metadata intent has changed.
CREATE FUNCTION library_review_proposals(outcome jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE AS $$
    SELECT jsonb_agg(hit-'candidate') FROM jsonb_array_elements(browse_array(outcome->'candidates')) hit
$$;
CREATE FUNCTION library_review_archive() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO library_review_event(item_id,operation,evidence,original,choices,previous_edits,previous_entity)
    SELECT i.id,'metadata.proposals_archived',jsonb_build_object('title',i.title,'ids',i.ids,'year',i.year),
           OLD.original,library_review_proposals(OLD.outcome),OLD.local_edits,OLD.entity_id
    FROM media_item i WHERE i.id=CASE
        WHEN OLD.local_id ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' THEN OLD.local_id::uuid END;
    RETURN NEW;
END $$;
CREATE TRIGGER library_review_archive BEFORE UPDATE OF intent ON metadata_item
    FOR EACH ROW WHEN (OLD.intent<>NEW.intent AND OLD.outcome ? 'candidates')
    EXECUTE FUNCTION library_review_archive();
CREATE INDEX library_review_activity ON admin_event(subject,occurred_at DESC);
CREATE TABLE library_review_decision (
    item_id uuid PRIMARY KEY REFERENCES media_item(id) ON DELETE CASCADE,
    dismissed text,
    absolute_order boolean NOT NULL DEFAULT false
);

-- Keep the scanned season and episode numbers intact. Only change the view
-- used to resolve unbound siblings against an explicit series placement.
CREATE OR REPLACE VIEW metadata_hierarchy_parent AS
SELECT s.id AS scope_id, s.library_id, s.kind,
       CASE WHEN d.absolute_order THEN NULL ELSE s.number END AS number, s.ids,
       b.local_id AS binding_id, b.entity_id, b.language, p.edition->'record' AS record
FROM media_item s JOIN library l ON l.id=s.library_id
LEFT JOIN library_review_decision d ON d.item_id=s.id AND s.kind='season'
JOIN metadata_item b ON b.local_id=(CASE WHEN s.kind='season' AND (s.number IS NULL OR d.absolute_order)
    THEN s.parent_id ELSE s.id END)::text
JOIN metadata_snapshot p USING(entity_id,language)
WHERE s.kind IN ('tv','anime','season','artist','album') AND s.available AND l.enrich
    AND b.state='ready' AND p.edition IS NOT NULL
    AND EXISTS (SELECT FROM media_item owner WHERE owner.id::text=b.local_id
        AND owner.available AND owner.library_id=s.library_id);

CREATE OR REPLACE VIEW metadata_hierarchy_child AS
SELECT i.id, i.parent_id, i.kind,
       CASE WHEN d.absolute_order AND i.title='Episode '||i.number THEN 'Episode '||i.absolute ELSE i.title END AS title,
       i.creator, i.year, i.disc, CASE WHEN d.absolute_order THEN i.absolute ELSE i.number END AS number, i.absolute
FROM media_item i LEFT JOIN metadata_item b ON b.local_id=i.id::text
LEFT JOIN library_review_decision d ON d.item_id=i.parent_id AND i.kind='episode'
WHERE i.available AND i.parent_id IS NOT NULL AND i.kind IN ('season','episode','track','album')
    AND (i.kind='album' OR i.number IS NOT NULL)
    AND (NOT coalesce(d.absolute_order,false) OR i.absolute>0)
    AND (b.local_id IS NULL OR (b.state='no_match' AND b.error_code='parent_required'
        AND b.entity_id IS NULL AND b.local_edits='{}' AND b.payload-'key'=b.original));

-- The durable inventory and metadata intent are the queue. Never manufacture
-- lookup intents for items that are waiting for parent evidence.
CREATE VIEW library_review_queue AS
SELECT r.*, coalesce(d.absolute_order,false) AS absolute_order,
       CASE WHEN d.dismissed=r.fingerprint THEN 'rejected'
            WHEN r.issue IS NOT NULL OR r.state='needs_selection' THEN 'pending'
            WHEN r.state IN ('queued','pending') OR (r.replacing AND r.refresh_error IS NULL) THEN 'pending'
            WHEN NOT r.enabled AND r.state IS DISTINCT FROM 'ready' THEN 'blocked'
            WHEN r.state IS NULL OR r.error_code='parent_required' THEN 'blocked'
            WHEN r.state IN ('failed','deleted','no_match') OR r.refresh_error IS NOT NULL THEN 'retryable'
            ELSE 'matched' END AS status,
       md5(concat_ws('|',r.fingerprint,r.version_key,d.dismissed,d.absolute_order)) AS version
FROM (
    SELECT i.id,i.library_id,i.kind,i.title,i.year,i.number,l.enrich AS enabled,m.state,m.error_code,
           m.entity_id,m.local_id IS NOT NULL AS has_lookup,s.error_code AS refresh_error,
           t.entity_id IS DISTINCT FROM m.entity_id AS replacing, f.issue,
           md5(jsonb_build_array(i.key,i.ids,m.intent,m.state,m.error_code,m.entity_id,t.entity_id,
               f.issue,f.stamp,s.error_code)::text) AS fingerprint,
           concat_ws('|',i.xmin::text,m.xmin::text,l.enrich) AS version_key
    FROM media_item i JOIN library l ON l.id=i.library_id
    LEFT JOIN metadata_item m ON m.local_id=i.id::text
    LEFT JOIN metadata_target t ON t.local_id=m.local_id
    LEFT JOIN metadata_snapshot s ON s.entity_id=t.entity_id AND s.language=t.language
    LEFT JOIN LATERAL (
        SELECT lf.issue,lf.stamp FROM media_source ms JOIN library_file lf ON lf.id=ms.file_id
        WHERE ms.item_id=i.id AND lf.issue IN ('sidecar_conflict','sidecar_unverified','invalid_sidecar')
            AND lf.missing_since IS NULL AND NOT lf.retired
        ORDER BY lf.issue,lf.id LIMIT 1
    ) f ON true
    WHERE i.available AND (m.local_id IS NOT NULL OR i.kind IN
        ('artist','album','track','movie','tv','anime','season','episode','book','audiobook'))
) r LEFT JOIN library_review_decision d ON d.item_id=r.id;

-- Similarity only proposes a comparison. It never writes an identity or a link.
CREATE VIEW library_review_duplicates AS
SELECT i.id,other.id AS other_id,other.title,other.year FROM media_item i JOIN media_item other
    ON i.library_id=other.library_id AND i.kind=other.kind AND i.id<>other.id
    AND lower(i.title)=lower(other.title) AND i.year IS NOT DISTINCT FROM other.year
    AND i.parent_id IS NOT DISTINCT FROM other.parent_id
WHERE i.available AND other.available AND i.kind IN ('movie','tv','anime','artist','album','book','audiobook');
