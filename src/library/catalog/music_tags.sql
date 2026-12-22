-- Project only the changed tracks. Pick one inspected copy so positions and
-- MBIDs from two different pressings cannot be paired accidentally.
WITH scope AS MATERIALIZED (
    SELECT t.id, a.primary_artist_id
    FROM music_tracks t JOIN entities e ON e.id=t.id
    JOIN music_albums a ON a.id=e.parent_id WHERE t.id=ANY($1::uuid[])
), tags AS MATERIALIZED (
    SELECT s.id, substr(d.key,17) AS tag, d.ordinal, btrim(d.value) AS value
    FROM scope s CROSS JOIN LATERAL (
        SELECT f.id FROM entity_files x JOIN library_files f ON f.id=x.file_id
        WHERE x.entity_id=s.id AND f.status='ok' AND f.class='primary'
          AND NOT f.inspection_pending AND NOT f.rescan_needed
        ORDER BY f.size_bytes DESC, f.id LIMIT 1
    ) file JOIN library_files_details d ON d.file_id=file.id
    WHERE starts_with(d.key,'probe_music_tag_') AND btrim(d.value)<>''
), counts AS MATERIALIZED (
    SELECT id, count(*) FILTER (WHERE tag='artists') AS artists,
           count(*) FILTER (WHERE tag='artist') AS artist,
           count(*) FILTER (WHERE tag='musicbrainz_artistid') AS mbids,
           count(*) FILTER (WHERE tag='work') AS works,
           count(*) FILTER (WHERE tag='musicbrainz_workid') AS work_ids
    FROM tags GROUP BY id
), names AS (
    SELECT t.id, t.tag, t.value, t.ordinal, r.role, r.priority,
           t.tag IN ('artist','artists') AS performer,
           coalesce(nullif(n.artists,0),n.artist) AS members, n.mbids
    FROM tags t JOIN counts n USING(id) JOIN (VALUES
        ('artists','performer',1), ('artist','performer',2), ('featured_artist','featured',3),
        ('composer','composer',4), ('lyricist','lyricist',5), ('conductor','conductor',6),
        ('orchestra','orchestra',7), ('ensemble','ensemble',8), ('performer','performer',9),
        ('performers','performer',10), ('soloist','performer',11), ('producer','producer',12),
        ('engineer','engineer',13), ('mixer','mixer',14), ('remixer','remixer',15),
        ('arranger','arranger',16), ('writer','other',17), ('librettist','other',18)
    ) r(tag,role,priority) ON r.tag=t.tag
    WHERE t.tag<>'artist' OR n.artists=0
), printed AS (
    SELECT n.*, coalesce(c.value,n.value) AS name,
           CASE WHEN n.performer AND n.members=n.mbids AND pg_input_is_valid(m.value,'uuid')
                THEN nullif(m.value::uuid,'00000000-0000-0000-0000-000000000000') END AS mbid
    FROM names n
    LEFT JOIN tags m ON m.id=n.id AND m.tag='musicbrainz_artistid' AND m.ordinal=n.ordinal
    LEFT JOIN tags c ON c.id=n.id AND n.performer AND c.tag='artist_credit' AND n.members=1 AND c.ordinal=0
), credits AS MATERIALIZED (
    SELECT p.id, p.role, p.tag, p.name, p.mbid,
           (row_number() OVER (PARTITION BY p.id ORDER BY p.priority,p.ordinal)-1)::integer AS ordinal,
           CASE WHEN p.performer AND p.members=1 THEN coalesce(
               (SELECT CASE WHEN count(*)=1 THEN min(c.artist_id::text)::uuid END
                FROM music_credits c WHERE c.entity_id=p.id AND c.role='performer'),
               CASE WHEN NOT EXISTS (SELECT FROM music_credits c WHERE c.entity_id=p.id AND c.role='performer')
                    THEN s.primary_artist_id END) END AS artist_id
    FROM printed p JOIN scope s USING(id)
), save_names AS (
    INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name,artist_id,musicbrainz_key)
    SELECT id,'local',ordinal,role,tag,name,
           CASE WHEN NOT EXISTS (SELECT FROM entities_details d
                WHERE d.entity_id=credits.artist_id AND d.key='musicbrainz'
                  AND lower(d.value)<>credits.mbid::text
                  -- A tag that the albums proved wrong says nothing.
                  AND NOT EXISTS (SELECT FROM entities_details r WHERE r.entity_id=d.entity_id
                      AND r.key='musicbrainz_rejected' AND r.value=credits.mbid::text))
               THEN artist_id END, mbid
    FROM credits
    ON CONFLICT (entity_id,source,ordinal) DO UPDATE SET
        (role,label,name,artist_id,musicbrainz_key) =
        (excluded.role,excluded.label,excluded.name,excluded.artist_id,excluded.musicbrainz_key)
    WHERE (music_contributors.role,music_contributors.label,music_contributors.name,
           music_contributors.artist_id,music_contributors.musicbrainz_key) IS DISTINCT FROM
          (excluded.role,excluded.label,excluded.name,excluded.artist_id,excluded.musicbrainz_key)
), prune_names AS (
    DELETE FROM music_contributors c USING scope s
    WHERE c.entity_id=s.id AND c.source='local'
      AND NOT EXISTS (SELECT FROM credits x WHERE x.id=s.id AND x.ordinal=c.ordinal)
), works AS MATERIALIZED (
    SELECT t.id,t.ordinal,
        max(value) FILTER (WHERE tag='work') AS title,
        nullif(max(value) FILTER (WHERE tag='musicbrainz_workid' AND pg_input_is_valid(value,'uuid')
            AND (n.works=0 OR n.works=n.work_ids))::uuid,'00000000-0000-0000-0000-000000000000') AS mbid,
        coalesce(max(value) FILTER (WHERE tag='movementname'),max(value) FILTER (WHERE tag='movement')) AS movement,
        max(value::integer) FILTER (WHERE tag='movementnumber' AND value ~ '^[1-9][0-9]{0,5}$') AS number,
        max(value::integer) FILTER (WHERE tag='movementtotal' AND value ~ '^[1-9][0-9]{0,5}$') AS total
    FROM tags t JOIN counts n USING(id)
    WHERE tag IN ('work','musicbrainz_workid','movement','movementname','movementnumber','movementtotal')
    GROUP BY t.id,t.ordinal
), save_works AS (
    INSERT INTO music_works(entity_id,source,ordinal,musicbrainz_key,title,movement,movement_number,movement_total)
    SELECT id,'local',ordinal,mbid,title,movement,number,total FROM works
    WHERE coalesce(mbid::text,title,movement) IS NOT NULL
    ON CONFLICT (entity_id,source,ordinal) DO UPDATE SET
        (musicbrainz_key,title,movement,movement_number,movement_total) =
        (excluded.musicbrainz_key,excluded.title,excluded.movement,excluded.movement_number,excluded.movement_total)
    WHERE (music_works.musicbrainz_key,music_works.title,music_works.movement,
           music_works.movement_number,music_works.movement_total) IS DISTINCT FROM
          (excluded.musicbrainz_key,excluded.title,excluded.movement,excluded.movement_number,excluded.movement_total)
)
DELETE FROM music_works w USING scope s
WHERE w.entity_id=s.id AND w.source='local' AND NOT EXISTS (
    SELECT FROM works x WHERE x.id=s.id AND x.ordinal=w.ordinal AND coalesce(x.mbid::text,x.title,x.movement) IS NOT NULL
)
