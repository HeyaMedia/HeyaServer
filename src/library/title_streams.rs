//! Keep `title_streams` true: what the files of each film and show have in
//! picture, sound and languages. Triggers note an item in `title_streams_due`
//! when its files change, and this task looks at the films and shows of those.
//! The rules for reading a stream are here too, for the filters that ask files.
use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PAUSE: Duration = Duration::from_secs(2);
/// Changes taken at once. A new show has one for each episode.
const BATCH: i64 = 500;

/// Codecs that also hold the cover art of a video file.
pub(crate) const PICTURES: &str = "('mjpeg','png','bmp','gif')";
pub(crate) const LANGUAGE_KEY: &str = "split_part(replace(lower(s.language),'_','-'),'-',1)";
pub(crate) const RESOLUTION: &str = "CASE WHEN s.width>=3840 OR s.height>=2160 THEN '2160p'
    WHEN s.width>=1800 OR s.height>=1000 THEN '1080p'
    WHEN s.width>=1200 OR s.height>=700 THEN '720p'
    WHEN s.width IS NOT NULL OR s.height IS NOT NULL THEN 'sd' END";
pub(crate) const DOLBY_VISION_STREAM: &str = concat!(
    "EXISTS(SELECT FROM library_files_details dv
    WHERE dv.file_id=s.file_id AND dv.ordinal=s.stream_index
      AND (dv.key='probe_stream_dv_profile'
        OR (dv.key='probe_stream_codec_tag_string' AND dv.value IN ",
    crate::library::probe::dolby_vision_tags!(),
    ")))"
);
/// As `item_audio_codecs` names them.
pub(crate) const AUDIO_CODEC: &str = "heya_audio_codec(s.codec)";
/// The DTS extensions are probe profiles of the `dts` codec.
pub(crate) const DTS_PROFILES: &[(&str, &str)] = &[("dts_hd", "DTS-HD%"), ("dts_x", "%DTS:X%")];

pub(crate) fn not_picture() -> String {
    format!(
        "(s.codec IS NULL OR s.codec NOT IN {PICTURES}
          OR NOT EXISTS(SELECT FROM library_files_details pic WHERE pic.file_id=s.file_id
                AND pic.key='probe_stream_attached_pic' AND pic.ordinal=s.stream_index
                AND pic.value='true'))"
    )
}

pub(crate) fn dts_profile(pattern: &str) -> String {
    format!(
        "EXISTS(SELECT FROM library_files_details p WHERE p.file_id=s.file_id
            AND p.key='probe_stream_profile' AND p.ordinal=s.stream_index AND p.value LIKE '{pattern}')"
    )
}

/// The CTE `title_files`: the playable files of the titles in a CTE `scoped`
/// of `id` and `kind`. A series has those of its episodes.
pub(crate) const FILES: &str = "title_files AS MATERIALIZED (
            SELECT sources.title,sources.file_id FROM (
                SELECT r.id AS title,m.file_id FROM scoped r JOIN entity_files m ON m.entity_id=r.id
                UNION ALL
                SELECT r.id,m.file_id FROM scoped r
                JOIN entities season ON season.parent_id=r.id AND season.available
                LEFT JOIN entities episode ON episode.parent_id=season.id AND episode.available
                JOIN entity_files m ON m.entity_id=coalesce(episode.id,season.id)
                WHERE r.kind='series'
                UNION ALL
                SELECT r.id,m.file_id FROM scoped r
                JOIN entities episode ON episode.parent_id=r.id AND episode.available
                JOIN entity_files m ON m.entity_id=episode.id
                WHERE r.kind='season'
            ) sources JOIN library_files f ON f.id=sources.file_id AND f.status='ok'
        )";

/// `title_files` and, as the CTE `live`, what `title_streams` should hold for
/// the titles in `scoped`: `title`, `field` and `value`.
pub(crate) fn live() -> String {
    let picture = not_picture();
    let profiles: String = DTS_PROFILES
        .iter()
        .map(|(id, pattern)| {
            format!(
                " UNION ALL SELECT 'audio_codec','{id}' WHERE s.kind='audio' AND s.codec='dts' AND {}",
                dts_profile(pattern)
            )
        })
        .collect();
    format!(
        "{FILES}, live AS MATERIALIZED (
            SELECT t.title,v.field,left(v.value,200) AS value
            FROM title_files t JOIN file_streams s ON s.file_id=t.file_id
            CROSS JOIN LATERAL (
                SELECT shape.field,shape.value FROM (VALUES
                    ('resolution',{RESOLUTION}),('video_codec',s.codec)) shape(field,value)
                WHERE s.kind='video' AND s.source='embedded' AND {picture}
                UNION ALL
                SELECT 'hdr',range.value FROM (VALUES
                    (CASE WHEN s.hdr THEN 'hdr' END),
                    (CASE WHEN s.color_transfer='smpte2084' THEN 'hdr10' END),
                    (CASE WHEN s.color_transfer='arib-std-b67' THEN 'hlg' END),
                    (CASE WHEN NOT s.hdr AND s.width IS NOT NULL AND s.codec NOT IN {PICTURES}
                        AND NOT {DOLBY_VISION_STREAM} THEN 'sdr' END)) range(value)
                WHERE s.kind='video' AND s.source='embedded'
                UNION ALL
                SELECT 'audio_codec',{AUDIO_CODEC} WHERE s.kind='audio' AND s.source='embedded'
                {profiles}
                UNION ALL
                SELECT s.kind||'_language',{LANGUAGE_KEY} WHERE s.kind IN ('audio','subtitle')
            ) v(field,value)
            WHERE v.value<>''
            UNION
            SELECT e.id,flag.field,flag.value FROM scoped r JOIN entities e ON e.id=r.id
            CROSS JOIN LATERAL (VALUES
                ('hdr',CASE WHEN e.dolby_vision THEN 'dolby_vision' END),
                ('hdr',CASE WHEN e.dolby_vision THEN 'hdr' END),
                ('hdr',CASE WHEN e.hdr10_plus THEN 'hdr10_plus' END),
                ('audio_codec',CASE WHEN e.atmos THEN 'atmos' END)) flag(field,value)
            WHERE flag.value IS NOT NULL
        )"
    )
}

/// The films and shows of a CTE `due` of `entity_id`.
const TITLES: &str = "SELECT DISTINCT x.id FROM due d JOIN entities e ON e.id=d.entity_id
     LEFT JOIN entities p ON p.id=e.parent_id
     LEFT JOIN entities g ON g.id=p.parent_id
     CROSS JOIN LATERAL (VALUES (e.id,e.kind),(p.id,p.kind),(g.id,g.kind)) x(id,kind)
     WHERE x.kind IN ('movie','series')";

/// The titles that `title_streams` may be wrong about. Mostly there are none.
pub(crate) async fn stale(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH due AS MATERIALIZED (SELECT DISTINCT entity_id FROM title_streams_due) {TITLES}"
    )))
    .fetch_all(pool)
    .await
}

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    loop {
        let more = match pass(&pool).await {
            Ok(changes) => changes == BATCH,
            Err(error) => {
                tracing::warn!(%error, "could not note the streams of films and shows");
                false
            }
        };
        if stop.is_cancelled() {
            return Ok(());
        }
        if !more {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(PAUSE) => {}
            }
        }
    }
}

/// Look at the titles of the oldest changes. Gives how many changes that were.
pub(crate) async fn pass(pool: &PgPool) -> sqlx::Result<i64> {
    let mut tx = pool.begin().await?;
    // Two at once could write what the other has just found to be old.
    if !sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext('title_streams'))")
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(0);
    }
    let (changes, titles): (i64, Vec<Uuid>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH due AS (DELETE FROM title_streams_due WHERE id IN (
             SELECT id FROM title_streams_due ORDER BY id LIMIT $1) RETURNING entity_id)
         SELECT (SELECT count(*) FROM due),ARRAY({TITLES})"
    )))
    .bind(BATCH)
    .fetch_one(&mut *tx)
    .await?;
    if changes == 0 {
        return Ok(0);
    }
    if !titles.is_empty() {
        refresh(&mut tx, &titles).await?;
    }
    tx.commit().await?;
    Ok(changes)
}

async fn refresh(conn: &mut PgConnection, titles: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query("SET LOCAL jit=off").execute(&mut *conn).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "WITH scoped AS MATERIALIZED (SELECT id,kind FROM entities
             WHERE id=ANY($1) AND available AND kind IN ('movie','series')), {},
         gone AS (DELETE FROM title_streams k WHERE k.title_id=ANY($1) AND NOT EXISTS (
             SELECT FROM live l WHERE (l.title,l.field,l.value)=(k.title_id,k.field,k.value)))
         INSERT INTO title_streams(title_id,field,value) SELECT title,field,value FROM live
         ON CONFLICT DO NOTHING",
        live()
    )))
    .bind(titles)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of `title_streams`, and what the files say, as text.
    async fn both(pool: &PgPool) -> sqlx::Result<(String, String)> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH scoped AS MATERIALIZED (SELECT id,kind FROM entities
                 WHERE available AND kind IN ('movie','series')), {}
             SELECT coalesce((SELECT string_agg(concat_ws(':',e.title,field,value),' ' ORDER BY e.title,field,value COLLATE \"C\")
                     FROM title_streams k JOIN entities e ON e.id=k.title_id),''),
                    coalesce((SELECT string_agg(concat_ws(':',e.title,field,value),' ' ORDER BY e.title,field,value COLLATE \"C\")
                     FROM live JOIN entities e ON e.id=live.title),'')",
            live()
        )))
        .fetch_one(pool)
        .await
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn kept_streams_follow_the_files() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("title_streams_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','tv');
             INSERT INTO library_paths(library_id,path) VALUES (md5('l')::uuid,'/l');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('film','movie',NULL),('show','series',NULL),('other','series',NULL),
                 ('s1','season','show'),('s2','season','other'),
                 ('e1','episode','s1'),('e2','episode','s1'),('e3','episode','s2')) x(k,kind,parent);
             INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp)
               SELECT md5('f'||k)::uuid,p.library_id,p.id,k||'.mkv','primary',1,now(),k
               FROM library_paths p,unnest(ARRAY['film','e1','e2','e3']) k;
             INSERT INTO entity_files(entity_id,file_id,library_id)
               SELECT md5(k)::uuid,md5('f'||k)::uuid,md5('l')::uuid FROM unnest(ARRAY['film','e1','e2','e3']) k;
             INSERT INTO file_streams(file_id,kind,codec,stream_index,width,height,language) VALUES
               (md5('ffilm')::uuid,'video','hevc',0,3840,2160,NULL),(md5('ffilm')::uuid,'audio','dts',1,NULL,NULL,'en-GB'),
               (md5('fe1')::uuid,'video','h264',0,1280,720,NULL),(md5('fe1')::uuid,'audio','pcm_s16le',1,NULL,NULL,'dan'),
               (md5('fe2')::uuid,'video','h264',0,1920,1080,NULL),(md5('fe2')::uuid,'subtitle','subrip',1,NULL,NULL,'ger'),
               (md5('fe3')::uuid,'video','mjpeg',0,600,600,NULL);
             INSERT INTO library_files_details(file_id,key,ordinal,value) VALUES
               (md5('ffilm')::uuid,'probe_stream_profile',1,'DTS-HD MA'),
               (md5('fe3')::uuid,'probe_stream_attached_pic',0,'true')",
        )
        .execute(&pool)
        .await?;
        while pass(&pool).await? > 0 {}
        let (kept, files) = both(&pool).await?;
        assert_eq!(
            files,
            "film:audio_codec:dts film:audio_codec:dts_hd film:audio_language:en \
             film:hdr:sdr film:resolution:2160p film:video_codec:hevc show:audio_codec:pcm \
             show:audio_language:dan show:hdr:sdr show:resolution:1080p show:resolution:720p \
             show:subtitle_language:ger show:video_codec:h264"
        );
        assert_eq!(kept, files);
        // Each of these changes what a title has, and only a trigger can tell.
        for change in [
            "UPDATE file_streams SET codec='av1' WHERE file_id=md5('fe1')::uuid AND kind='video'",
            "DELETE FROM file_streams WHERE file_id=md5('fe2')::uuid AND kind='subtitle'",
            "UPDATE library_files SET status='error' WHERE id=md5('fe2')::uuid",
            "UPDATE library_files SET status='ok' WHERE id=md5('fe2')::uuid",
            "UPDATE entities SET parent_id=md5('s2')::uuid WHERE id=md5('e2')::uuid",
            "UPDATE entities SET available=false WHERE id=md5('s2')::uuid",
            "UPDATE entities SET available=true WHERE id=md5('s2')::uuid",
            "UPDATE entities SET atmos=true WHERE id=md5('film')::uuid",
            "UPDATE entity_files SET entity_id=md5('film')::uuid WHERE file_id=md5('fe2')::uuid",
            "DELETE FROM entity_files WHERE file_id=md5('fe2')::uuid",
            "DELETE FROM entities WHERE id=md5('e1')::uuid",
            "DELETE FROM library_files WHERE id=md5('ffilm')::uuid",
        ] {
            let (_, before) = both(&pool).await?;
            sqlx::query(change).execute(&pool).await?;
            assert!(!stale(&pool).await?.is_empty(), "{change}");
            while pass(&pool).await? > 0 {}
            assert!(stale(&pool).await?.is_empty(), "{change}");
            let (kept, files) = both(&pool).await?;
            assert_ne!(files, before, "{change}");
            assert_eq!(kept, files, "{change}");
        }
        Ok(())
    }
}
