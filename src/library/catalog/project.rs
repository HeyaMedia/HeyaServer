use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

pub(super) async fn refresh(
    conn: &mut PgConnection,
    library_id: Uuid,
    affected: &[Uuid],
) -> Result<()> {
    if affected.is_empty() {
        return Ok(());
    }
    refresh_files(conn, library_id, affected).await?;
    refresh_parents(conn, library_id, affected, &["season", "album"]).await?;
    // An artist shows what its songs have, also those of other artists' albums
    // that credit it. Callers need not know them.
    let above: Vec<Uuid> = sqlx::query_scalar(
        "SELECT unnest($1::uuid[])
         UNION SELECT c.artist_id FROM music_credits c WHERE c.entity_id=ANY($1)
         UNION SELECT parent_id FROM entities
             WHERE id=ANY($1) AND kind IN ('album','season') AND parent_id IS NOT NULL",
    )
    .bind(affected)
    .fetch_all(&mut *conn)
    .await?;
    refresh_parents(conn, library_id, &above, &["series", "artist"]).await
}

/// Refresh the artists whose marks are not those of their songs, such as one
/// whose last credit went to somebody else. Gives how many there were.
pub(crate) async fn tidy_artists(conn: &mut PgConnection) -> Result<usize> {
    let wrong: Vec<(Uuid, Vec<Uuid>)> = sqlx::query_as(
        "WITH held AS (
             SELECT parent_id AS artist,lossless FROM entities WHERE kind='album' AND available
             UNION ALL
             SELECT c.artist_id,t.lossless FROM music_credits c
             JOIN entities t ON t.id=c.entity_id AND t.available
         ), marks AS (
             SELECT artist,bool_or(lossless) AS lossless FROM held GROUP BY artist
         )
         SELECT e.library_id,array_agg(e.id) FROM entities e LEFT JOIN marks m ON m.artist=e.id
         WHERE e.kind='artist' AND (e.available,e.lossless)
             IS DISTINCT FROM (m.artist IS NOT NULL,coalesce(m.lossless,false))
         GROUP BY e.library_id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (library, artists) in &wrong {
        refresh_parents(conn, *library, artists, &["artist"]).await?;
    }
    Ok(wrong.iter().map(|(_, artists)| artists.len()).sum())
}

/// Write what `heard` found for the entries of `scoped` to `item_audio_codecs`.
/// What stays the same is not written.
macro_rules! write_codecs {
    ($found:literal) => {
        concat!(
            "WITH ",
            $found,
            ", gone AS (
                 DELETE FROM item_audio_codecs x USING scoped e WHERE x.entity_id=e.id
                     AND NOT EXISTS (SELECT FROM heard h WHERE h.id=x.entity_id AND h.codec=x.codec)
             )
             INSERT INTO item_audio_codecs(entity_id,codec) SELECT id,codec FROM heard
             ON CONFLICT DO NOTHING"
        )
    };
}

/// The codecs of the songs, from the files that `lossless` is read from.
const SONG_CODECS: &str = write_codecs!(
    "scoped AS MATERIALIZED (
         SELECT id FROM entities WHERE library_id=$1 AND id=ANY($2) AND kind='track'
     ), heard AS MATERIALIZED (
         SELECT DISTINCT e.id,heya_audio_codec(s.codec) AS codec
         FROM scoped e JOIN entity_files ef ON ef.entity_id=e.id
         JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND f.class='primary'
         JOIN file_streams s ON s.file_id=f.id AND s.kind='audio' AND s.codec IS NOT NULL
     )"
);

/// Those of albums and artists, from what is under them and, for an artist,
/// from the songs that credit it.
const PARENT_CODECS: &str = write_codecs!(
    "scoped AS MATERIALIZED (
         SELECT id,kind FROM entities WHERE library_id=$1 AND id=ANY($2) AND kind=ANY($3)
             AND kind IN ('album','artist')
     ), heard AS MATERIALIZED (
         SELECT p.id,x.codec FROM scoped p
         JOIN entities c ON c.parent_id=p.id AND c.available
         JOIN item_audio_codecs x ON x.entity_id=c.id
         UNION
         SELECT p.id,x.codec FROM scoped p
         JOIN music_credits cr ON cr.artist_id=p.id
         JOIN entities t ON t.id=cr.entity_id AND t.available
         JOIN item_audio_codecs x ON x.entity_id=t.id
         WHERE p.kind='artist'
     )"
);

async fn refresh_files(conn: &mut PgConnection, library_id: Uuid, affected: &[Uuid]) -> Result<()> {
    sqlx::query(concat!(
        "WITH scoped AS MATERIALIZED (
             SELECT id FROM entities WHERE library_id=$1
             AND id=ANY($2)
             AND kind IN ('movie','episode','track','book','audiobook')
         ), parts AS (
             SELECT ef.entity_id,ef.edition_label,ef.part_number,count(*) AS files,
                    max(f.duration_ms) FILTER (WHERE f.status='ok') AS duration_ms,
                    bool_or(q.uhd) AS uhd,bool_or(q.hdr) AS hdr,bool_or(q.lossless) AS lossless,
                    bool_or(d.dolby_vision) AS dolby_vision,bool_or(d.hdr10_plus) AS hdr10_plus,
                    bool_or(q.atmos OR d.atmos) AS atmos
             FROM scoped e JOIN entity_files ef ON ef.entity_id=e.id
             -- An item with an unreadable or encrypted file stays listed, and is not playable.
             JOIN library_files f ON f.id=ef.file_id AND f.status<>'missing' AND f.class='primary'
             LEFT JOIN LATERAL (
                 SELECT bool_or(kind='video' AND (width>=3840 OR height>=2160)) AS uhd,
                        bool_or(kind='video' AND hdr) AS hdr,
                        bool_or(kind='audio' AND (codec IN ('flac','alac','wavpack','ape','truehd','mlp',
                            'tta','shorten','als','tak','wmalossless') OR left(codec,4) IN ('pcm_','dsd_'))) AS lossless,
                        coalesce(bool_or(kind='audio' AND source='embedded' AND title ILIKE '%atmos%'),false) AS atmos
                 FROM file_streams s WHERE s.file_id=f.id AND f.status='ok' AND s.kind IN ('video','audio')
             ) q ON true
             LEFT JOIN LATERAL (
                 SELECT bool_or(key='probe_stream_dv_profile' OR key='probe_stream_codec_tag_string') AS dolby_vision,
                        bool_or(key='probe_stream_hdr10plus') AS hdr10_plus,
                        coalesce(bool_or(key='probe_stream_profile'),false) AS atmos
                 FROM library_files_details x WHERE x.file_id=f.id AND f.status='ok'
                   AND (x.key='probe_stream_dv_profile'
                     OR x.key='probe_stream_codec_tag_string' AND x.value IN ", crate::library::probe::dolby_vision_tags!(), "
                     OR x.key='probe_stream_hdr10plus' AND x.value='true'
                     OR x.key='probe_stream_profile' AND x.value ILIKE '%atmos%')
             ) d ON true
             GROUP BY ef.entity_id,ef.edition_label,ef.part_number
         ), editions AS (
             SELECT entity_id,CASE WHEN count(duration_ms)>0 THEN
                        least(sum(duration_ms),9223372036854775807)::bigint END AS duration_ms,
                    bool_or(uhd) AS uhd,bool_or(hdr) AS hdr,bool_or(lossless) AS lossless,
                    bool_or(dolby_vision) AS dolby_vision,bool_or(hdr10_plus) AS hdr10_plus,
                    bool_or(atmos) AS atmos
             FROM parts GROUP BY entity_id,edition_label
         ), facts AS (
             SELECT entity_id,max(duration_ms) AS duration_ms,
                    bool_or(uhd) AS uhd,bool_or(hdr) AS hdr,bool_or(lossless) AS lossless,
                    bool_or(dolby_vision) AS dolby_vision,bool_or(hdr10_plus) AS hdr10_plus,
                    bool_or(atmos) AS atmos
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
                    coalesce(f.dolby_vision,false) AS dolby_vision,
                    coalesce(f.hdr10_plus,false) AS hdr10_plus,coalesce(f.atmos,false) AS atmos,
                    s.id IN (SELECT entity_id FROM several) AS several_files
             FROM scoped s JOIN entities e USING(id) LEFT JOIN facts f ON f.entity_id=s.id
         )
         UPDATE entities e SET available=p.available,duration_ms=p.duration_ms,
             uhd=p.uhd,hdr=p.hdr,lossless=p.lossless,
             dolby_vision=p.dolby_vision,hdr10_plus=p.hdr10_plus,atmos=p.atmos,
             several_files=p.several_files,changed_at=clock_timestamp()
         FROM projected p WHERE e.id=p.id AND (e.available,e.duration_ms,e.uhd,e.hdr,e.lossless,
                 e.dolby_vision,e.hdr10_plus,e.atmos,e.several_files)
             IS DISTINCT FROM (p.available,p.duration_ms,p.uhd,p.hdr,p.lossless,
                 p.dolby_vision,p.hdr10_plus,p.atmos,p.several_files)"),
    )
    .bind(library_id)
    .bind(affected)
    .execute(&mut *conn)
    .await?;
    sqlx::query(SONG_CODECS)
        .bind(library_id)
        .bind(affected)
        .execute(conn)
        .await?;
    Ok(())
}

async fn refresh_parents(
    conn: &mut PgConnection,
    library_id: Uuid,
    affected: &[Uuid],
    kinds: &[&str],
) -> Result<()> {
    sqlx::query(
        "WITH scoped AS MATERIALIZED (
             SELECT id,kind,duration_ms FROM entities
             WHERE library_id=$1 AND id=ANY($2) AND kind=ANY($3)
         ), grouped AS (
             SELECT p.id,count(c.id)>0 AS available,
                    CASE WHEN count(c.duration_ms)>0 THEN
                        least(sum(c.duration_ms),9223372036854775807)::bigint END AS duration_ms,
                    bool_or(c.uhd) AS uhd,bool_or(c.hdr) AS hdr,bool_or(c.lossless) AS lossless,
                    -- Only shows have these marks from what is under them.
                    bool_or(c.dolby_vision AND c.kind IN ('season','episode')) AS dolby_vision,
                    bool_or(c.hdr10_plus AND c.kind IN ('season','episode')) AS hdr10_plus,
                    bool_or(c.atmos AND c.kind IN ('season','episode')) AS atmos
             FROM scoped p LEFT JOIN entities c ON c.parent_id=p.id AND c.available
             GROUP BY p.id
         ), projected AS (
             SELECT p.id,g.available OR coalesce(performances.available,false) AS available,
                    CASE WHEN p.kind='album' THEN g.duration_ms ELSE p.duration_ms END AS duration_ms,
                    coalesce(g.uhd,false) AS uhd,coalesce(g.hdr,false) AS hdr,
                    coalesce(g.lossless,false) OR coalesce(performances.lossless,false) AS lossless,
                    coalesce(g.dolby_vision,false) AS dolby_vision,
                    coalesce(g.hdr10_plus,false) AS hdr10_plus,coalesce(g.atmos,false) AS atmos
             FROM scoped p JOIN grouped g USING(id)
             LEFT JOIN LATERAL (
                 SELECT count(*)>0 AS available,bool_or(t.lossless) AS lossless
                 FROM music_credits cr JOIN entities t ON t.id=cr.entity_id AND t.available
                 WHERE p.kind='artist' AND cr.artist_id=p.id
             ) performances ON true
         )
         UPDATE entities e SET available=p.available,duration_ms=p.duration_ms,
             uhd=p.uhd,hdr=p.hdr,lossless=p.lossless,
             dolby_vision=p.dolby_vision,hdr10_plus=p.hdr10_plus,atmos=p.atmos,changed_at=clock_timestamp()
         FROM projected p WHERE e.id=p.id AND (e.available,e.duration_ms,e.uhd,e.hdr,e.lossless,
                 e.dolby_vision,e.hdr10_plus,e.atmos)
             IS DISTINCT FROM (p.available,p.duration_ms,p.uhd,p.hdr,p.lossless,
                 p.dolby_vision,p.hdr10_plus,p.atmos)",
    )
    .bind(library_id)
    .bind(affected)
    .bind(kinds)
    .execute(&mut *conn)
    .await?;
    sqlx::query(PARENT_CODECS)
        .bind(library_id)
        .bind(affected)
        .bind(kinds)
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_show_has_the_marks_of_its_files() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("marks_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','tv');
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/p');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('show','series',NULL),('season','season','show'),('episode','episode','season'),
                 ('artist','artist',NULL),('album','album','artist'),
                 ('song','track','album')) AS s(k,kind,parent);
             INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp)
               SELECT md5(k)::uuid,md5('l')::uuid,md5('p')::uuid,k,'primary',1,now(),k
               FROM (VALUES ('episode'),('song')) AS f(k);
             INSERT INTO entity_files(entity_id,file_id,part_number,library_id)
               SELECT id,id,1,library_id FROM library_files;
             INSERT INTO library_files_details(file_id,key,ordinal,value) VALUES
               (md5('episode')::uuid,'probe_stream_codec_tag_string',0,'dvh1'),
               (md5('episode')::uuid,'probe_stream_hdr10plus',0,'true'),
               (md5('song')::uuid,'probe_stream_codec_tag_string',0,'hvc1'),
               (md5('song')::uuid,'probe_stream_profile',0,'Dolby Digital Plus + Dolby Atmos');
             INSERT INTO file_streams(file_id,kind,stream_index,title) VALUES
               (md5('episode')::uuid,'audio',1,'English Atmos');",
        )
        .execute(&pool)
        .await?;
        let mut db = pool.acquire().await?;
        let (library, items): (uuid::Uuid, Vec<uuid::Uuid>) = sqlx::query_as(
            "SELECT md5('l')::uuid,array_agg(id) FROM entities WHERE kind IN ('season','episode','album','track')",
        )
        .fetch_one(&mut *db)
        .await?;
        let mut marked = Vec::new();
        for query in [
            "SELECT 1",
            "UPDATE library_files SET status='missing' WHERE path='episode'",
        ] {
            sqlx::query(query).execute(&mut *db).await?;
            super::refresh(&mut db, library, &items).await?;
            let marks: Vec<String> = sqlx::query_scalar(
                "SELECT concat_ws(' ',title,CASE WHEN dolby_vision THEN 'dv' END,
                     CASE WHEN hdr10_plus THEN 'plus' END,CASE WHEN atmos THEN 'atmos' END)
                 FROM entities WHERE dolby_vision OR hdr10_plus OR atmos ORDER BY title",
            )
            .fetch_all(&mut *db)
            .await?;
            marked.push(marks);
        }
        // An album does not have the mark of its song.
        assert_eq!(
            marked[0],
            [
                "episode dv plus atmos",
                "season dv plus atmos",
                "show dv plus atmos",
                "song atmos"
            ]
        );
        assert_eq!(marked[1], ["song atmos"]);
        Ok(())
    }
}
