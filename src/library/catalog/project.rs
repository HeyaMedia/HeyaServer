use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

pub(super) async fn refresh(
    conn: &mut PgConnection,
    library_id: Uuid,
    affected: Option<&[Uuid]>,
) -> Result<()> {
    if affected.is_some_and(<[Uuid]>::is_empty) {
        return Ok(());
    }
    let mut changed = refresh_files(conn, library_id, affected).await?;
    for kinds in [["season", "album"], ["series", "artist"]] {
        changed += refresh_parents(conn, library_id, affected, &kinds).await?;
    }
    if affected.is_none() && changed > 0 {
        crate::http::notify_catalog_reset(conn, library_id).await?;
    }
    Ok(())
}

async fn refresh_files(
    conn: &mut PgConnection,
    library_id: Uuid,
    affected: Option<&[Uuid]>,
) -> Result<u64> {
    let rows = sqlx::query(
        "WITH scoped AS MATERIALIZED (
             SELECT id FROM entities WHERE library_id=$1
             AND ($2::uuid[] IS NULL OR id=ANY($2))
             AND kind IN ('movie','episode','track','book','audiobook')
         ), parts AS (
             SELECT ef.entity_id,ef.edition_label,ef.part_number,count(*) AS files,
                    max(f.duration_ms) FILTER (WHERE f.status='ok') AS duration_ms,
                    bool_or(q.uhd) AS uhd,bool_or(q.hdr) AS hdr,bool_or(q.lossless) AS lossless
             FROM scoped e JOIN entity_files ef ON ef.entity_id=e.id
             -- An item with an unreadable or encrypted file stays listed, and is not playable.
             JOIN library_files f ON f.id=ef.file_id AND f.status<>'missing' AND f.class='primary'
             LEFT JOIN LATERAL (
                 SELECT bool_or(kind='video' AND (width>=3840 OR height>=2160)) AS uhd,
                        bool_or(kind='video' AND hdr) AS hdr,
                        bool_or(kind='audio' AND (codec IN ('flac','alac','wavpack','ape','truehd','mlp',
                            'tta','shorten','als','tak','wmalossless') OR left(codec,4) IN ('pcm_','dsd_'))) AS lossless
                 FROM file_streams s WHERE s.file_id=f.id AND f.status='ok' AND s.kind IN ('video','audio')
             ) q ON true
             GROUP BY ef.entity_id,ef.edition_label,ef.part_number
         ), editions AS (
             SELECT entity_id,CASE WHEN count(duration_ms)>0 THEN
                        least(sum(duration_ms),9223372036854775807)::bigint END AS duration_ms,
                    bool_or(uhd) AS uhd,bool_or(hdr) AS hdr,bool_or(lossless) AS lossless
             FROM parts GROUP BY entity_id,edition_label
         ), facts AS (
             SELECT entity_id,max(duration_ms) AS duration_ms,
                    bool_or(uhd) AS uhd,bool_or(hdr) AS hdr,bool_or(lossless) AS lossless
             FROM editions GROUP BY entity_id
         ), several AS (
             SELECT DISTINCT entity_id FROM parts
             GROUP BY entity_id,part_number HAVING sum(files)>1
         ), projected AS (
             SELECT e.id,f.entity_id IS NOT NULL AS available,
                    CASE WHEN f.duration_ms IS NOT NULL THEN f.duration_ms
                         WHEN EXISTS (SELECT 1 FROM entity_metadata m WHERE m.entity_id=e.id
                                      AND m.provider_entity_key IS NOT NULL) THEN e.duration_ms END AS duration_ms,
                    coalesce(f.uhd,false) AS uhd,coalesce(f.hdr,false) AS hdr,coalesce(f.lossless,false) AS lossless,
                    s.id IN (SELECT entity_id FROM several) AS several_files
             FROM scoped s JOIN entities e USING(id) LEFT JOIN facts f ON f.entity_id=s.id
         )
         UPDATE entities e SET available=p.available,duration_ms=p.duration_ms,
             uhd=p.uhd,hdr=p.hdr,lossless=p.lossless,
             several_files=p.several_files,changed_at=clock_timestamp()
         FROM projected p WHERE e.id=p.id AND (e.available,e.duration_ms,e.uhd,e.hdr,e.lossless,e.several_files)
             IS DISTINCT FROM (p.available,p.duration_ms,p.uhd,p.hdr,p.lossless,p.several_files)",
    )
    .bind(library_id)
    .bind(affected)
    .execute(conn)
    .await?;
    Ok(rows.rows_affected())
}

async fn refresh_parents(
    conn: &mut PgConnection,
    library_id: Uuid,
    affected: Option<&[Uuid]>,
    kinds: &[&str],
) -> Result<u64> {
    let rows = sqlx::query(
        "WITH scoped AS MATERIALIZED (
             SELECT id,kind,duration_ms FROM entities
             WHERE library_id=$1 AND ($2::uuid[] IS NULL OR id=ANY($2)) AND kind=ANY($3)
         ), grouped AS (
             SELECT p.id,count(c.id)>0 AS available,
                    CASE WHEN count(c.duration_ms)>0 THEN
                        least(sum(c.duration_ms),9223372036854775807)::bigint END AS duration_ms,
                    bool_or(c.uhd) AS uhd,bool_or(c.hdr) AS hdr,bool_or(c.lossless) AS lossless
             FROM scoped p LEFT JOIN entities c ON c.parent_id=p.id AND c.available
             GROUP BY p.id
         ), projected AS (
             SELECT p.id,g.available OR coalesce(performances.available,false) AS available,
                    CASE WHEN p.kind='album' THEN g.duration_ms ELSE p.duration_ms END AS duration_ms,
                    coalesce(g.uhd,false) AS uhd,coalesce(g.hdr,false) AS hdr,
                    coalesce(g.lossless,false) OR coalesce(performances.lossless,false) AS lossless
             FROM scoped p JOIN grouped g USING(id)
             LEFT JOIN LATERAL (
                 SELECT count(*)>0 AS available,bool_or(t.lossless) AS lossless
                 FROM music_credits cr JOIN entities t ON t.id=cr.entity_id AND t.available
                 WHERE p.kind='artist' AND cr.artist_id=p.id
             ) performances ON true
         )
         UPDATE entities e SET available=p.available,duration_ms=p.duration_ms,
             uhd=p.uhd,hdr=p.hdr,lossless=p.lossless,changed_at=clock_timestamp()
         FROM projected p WHERE e.id=p.id AND (e.available,e.duration_ms,e.uhd,e.hdr,e.lossless)
             IS DISTINCT FROM (p.available,p.duration_ms,p.uhd,p.hdr,p.lossless)",
    )
    .bind(library_id)
    .bind(affected)
    .bind(kinds)
    .execute(conn)
    .await?;
    Ok(rows.rows_affected())
}
