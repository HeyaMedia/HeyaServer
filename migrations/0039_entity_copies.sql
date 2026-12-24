-- The same title in several libraries, or twice on one album. Lists show each
-- group once. Only items that share their record with another are here, whether
-- or not both can be played or seen: a reader checks that.
CREATE TABLE entity_copies (
    entity_id uuid PRIMARY KEY REFERENCES entities(id) ON DELETE CASCADE,
    group_id uuid NOT NULL
);
CREATE INDEX entity_copies_group ON entity_copies (group_id);

-- Items whose record, parent or number changed since their group was worked out.
CREATE TABLE entity_copies_due (entity_id uuid PRIMARY KEY);

CREATE FUNCTION entity_copies_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO entity_copies_due
    VALUES ((to_jsonb(CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END) ->> TG_ARGV[0])::uuid)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;

CREATE TRIGGER entity_metadata_copies_added AFTER INSERT ON entity_metadata
    FOR EACH ROW WHEN (NEW.match_state = 'ready') EXECUTE FUNCTION entity_copies_note('entity_id');
CREATE TRIGGER entity_metadata_copies_changed AFTER UPDATE OF match_state, provider_entity_key ON entity_metadata
    FOR EACH ROW WHEN ((OLD.match_state = 'ready' OR NEW.match_state = 'ready')
        AND (OLD.match_state, OLD.provider_entity_key) IS DISTINCT FROM (NEW.match_state, NEW.provider_entity_key))
    EXECUTE FUNCTION entity_copies_note('entity_id');
CREATE TRIGGER entity_metadata_copies_removed AFTER DELETE ON entity_metadata
    FOR EACH ROW WHEN (OLD.match_state = 'ready') EXECUTE FUNCTION entity_copies_note('entity_id');
CREATE TRIGGER entities_copies_moved AFTER UPDATE OF parent_id ON entities
    FOR EACH ROW WHEN (OLD.parent_id IS DISTINCT FROM NEW.parent_id) EXECUTE FUNCTION entity_copies_note('id');
CREATE TRIGGER music_tracks_copies AFTER UPDATE OF disc_number, track_number ON music_tracks
    FOR EACH ROW WHEN ((OLD.disc_number, OLD.track_number) IS DISTINCT FROM (NEW.disc_number, NEW.track_number))
    EXECUTE FUNCTION entity_copies_note('id');
CREATE TRIGGER tv_seasons_copies AFTER UPDATE OF season_number ON tv_seasons
    FOR EACH ROW WHEN (OLD.season_number IS DISTINCT FROM NEW.season_number) EXECUTE FUNCTION entity_copies_note('id');
CREATE TRIGGER tv_episodes_copies AFTER UPDATE OF episode_number ON tv_episodes
    FOR EACH ROW WHEN (OLD.episode_number IS DISTINCT FROM NEW.episode_number) EXECUTE FUNCTION entity_copies_note('id');

-- Work out the groups of these items again, with those of their children and
-- of every item that shares or shared a record with one of them.
CREATE FUNCTION entity_copies_refresh(changed uuid[]) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    affected uuid[];
    records uuid[];
BEGIN
    SELECT array_agg(id) INTO affected FROM (
        SELECT unnest(changed) AS id
        UNION SELECT e.id FROM entities e WHERE e.parent_id = ANY(changed)) x;
    SELECT array_agg(id) INTO affected FROM (
        SELECT unnest(affected) AS id
        UNION SELECT other.entity_id FROM entity_copies own JOIN entity_copies other USING (group_id)
              WHERE own.entity_id = ANY(affected)) x;
    SELECT array_agg(DISTINCT provider_entity_key) INTO records FROM entity_metadata
        WHERE entity_id = ANY(affected) AND match_state = 'ready';
    WITH members AS (
        SELECT e.id, first_value(e.id) OVER same AS group_id, count(*) OVER same AS copies
        FROM entity_metadata m JOIN entities e ON e.id = m.entity_id
        LEFT JOIN entity_metadata p ON p.entity_id = e.parent_id AND p.match_state = 'ready'
        LEFT JOIN music_tracks t ON t.id = e.id
        LEFT JOIN tv_series s ON s.id = e.id
        LEFT JOIN tv_seasons n ON n.id = e.id
        LEFT JOIN tv_episodes ep ON ep.id = e.id
        WHERE m.match_state = 'ready' AND m.provider_entity_key = ANY(records)
        -- A recording can be on several albums, or on one of them twice. Those
        -- stay apart: a copy has the same place under the same parent record.
        WINDOW same AS (PARTITION BY e.kind, m.provider_entity_key, coalesce(p.provider_entity_key, e.parent_id),
            s.anime, n.season_number, ep.episode_number, t.disc_number, t.track_number
            ORDER BY e.id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)
    ), gone AS (
        DELETE FROM entity_copies c
        WHERE (c.entity_id = ANY(affected) OR c.entity_id IN (SELECT id FROM members))
          AND NOT EXISTS (SELECT FROM members m WHERE m.id = c.entity_id AND m.copies > 1)
    )
    INSERT INTO entity_copies AS c SELECT id, group_id FROM members WHERE copies > 1
    ON CONFLICT (entity_id) DO UPDATE SET group_id = excluded.group_id
        WHERE c.group_id <> excluded.group_id;
END $$;

SELECT entity_copies_refresh(ARRAY(
    SELECT entity_id FROM entity_metadata WHERE match_state = 'ready' AND provider_entity_key IN (
        SELECT provider_entity_key FROM entity_metadata WHERE match_state = 'ready'
        GROUP BY provider_entity_key HAVING count(*) > 1)));
ANALYZE entity_copies;
