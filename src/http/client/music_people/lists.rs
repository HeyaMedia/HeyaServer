//! Keep the rows of the Credits page equal to the credits. One pass reads all
//! credits, which takes seconds, so it runs only after they changed.
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

static EDITED: Notify = Notify::const_new();
const PAUSE: Duration = Duration::from_secs(10 * 60);
/// Items also come and go without a change to their credits.
const LONGEST: Duration = Duration::from_secs(3600);

/// Someone changed the library by hand and expects to see it.
pub(crate) fn edited() {
    EDITED.notify_one();
}

pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let mut last: Option<(i64, Instant)> = None;
    // A start has enough to do. The rows of the last run are still there.
    tokio::select! {
        () = stop.cancelled() => return Ok(()),
        () = tokio::time::sleep(Duration::from_secs(60)) => {}
    }
    loop {
        match changes(&pool).await {
            Ok(now) => {
                if last.is_none_or(|(old, at)| old != now || at.elapsed() > LONGEST) {
                    match pass(&pool).await {
                        Ok(()) => last = Some((now, Instant::now())),
                        Err(error) => tracing::warn!(%error, "could not list the music credits"),
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "could not look for changed music credits"),
        }
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(PAUSE) => {}
            () = EDITED.notified() => {
                // One edit is often followed by more.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// A number that grows with every change to the credits and works.
async fn changes(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce(sum(n_tup_ins+n_tup_upd+n_tup_del),0)::bigint
         FROM pg_stat_user_tables WHERE relname IN ('music_contributors','music_works')",
    )
    .fetch_one(pool)
    .await
}

async fn pass(pool: &PgPool) -> sqlx::Result<()> {
    let started = Instant::now();
    // Both statements group several hundred thousand credits. They would
    // write their sorts to disk with the usual memory.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL work_mem = '256MB'")
        .execute(&mut *tx)
        .await?;
    let people = sqlx::query(concat!(
        "WITH ",
        credit!("JOIN libraries own ON own.id=e.library_id"),
        ",
        named AS MATERIALIZED (
            SELECT c.library_id,c.role,c.name,c.folded,c.mbid,c.artist_id,c.track_id,c.album_id
            FROM credit c WHERE c.",
        any_role!(),
        "),
        alias AS (
            SELECT folded,min(mbid::text)::uuid AS mbid FROM named WHERE mbid IS NOT NULL
            GROUP BY folded HAVING count(DISTINCT mbid)=1),
        artist AS (
            SELECT a.id,min(lower(d.value)) AS first,max(lower(d.value)) AS last FROM entities a
            LEFT JOIN entities_details d ON d.entity_id=a.id AND d.key='musicbrainz'
            WHERE a.kind='artist' AND a.available GROUP BY a.id),
        person AS (
            SELECT n.library_id,n.role,n.name,n.track_id,n.album_id,
                coalesce(n.mbid,a.mbid) AS mbid,
                coalesce('mbid:'||coalesce(n.mbid,a.mbid)::text,'name:'||n.folded) AS key,
                -- An artist that carries another ID is someone else.
                CASE WHEN coalesce(n.mbid,a.mbid) IS NULL OR artist.first IS NULL
                    OR (artist.first,artist.last)
                        =(coalesce(n.mbid,a.mbid)::text,coalesce(n.mbid,a.mbid)::text)
                    THEN artist.id END AS artist_id
            FROM named n LEFT JOIN alias a ON n.mbid IS NULL AND a.folded=n.folded
            LEFT JOIN artist ON artist.id=n.artist_id),
        listed AS (
            SELECT library_id,role,key,mode() WITHIN GROUP (ORDER BY name) AS name,
                string_agg(DISTINCT name,E'\\n' ORDER BY name) AS spellings,mbid,
                mode() WITHIN GROUP (ORDER BY artist_id) AS artist_id,
                count(DISTINCT track_id)::int AS tracks,count(DISTINCT album_id)::int AS albums
            FROM person GROUP BY library_id,role,key,mbid),
        fresh AS MATERIALIZED (
            SELECT listed.*,md5(ROW(role,key,name,spellings,mbid,artist_id,tracks,albums)::text)::uuid
                AS fingerprint FROM listed),
        gone AS (
            DELETE FROM music_role_people p WHERE NOT EXISTS (SELECT FROM fresh f
                WHERE f.library_id=p.library_id AND f.fingerprint=p.fingerprint))
        INSERT INTO music_role_people(library_id,fingerprint,role,key,name,spellings,mbid,
            artist_id,tracks,albums)
        SELECT library_id,fingerprint,role,key,name,spellings,mbid,artist_id,tracks,albums
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let works = sqlx::query(concat!(
        works!("true", "JOIN libraries own ON own.id=e.library_id"),
        ",
        placed AS (SELECT al.library_id,i.* FROM identified i JOIN entities al ON al.id=i.album_id),
        composed_by AS (
            SELECT u.library_id,u.key,array_agg(u.composer ORDER BY u.composer) AS keys,
                array_agg(n.name ORDER BY lower(n.name),n.key)
                    FILTER (WHERE n.name IS NOT NULL) AS names
            FROM (SELECT DISTINCT p.library_id,p.key,k.composer FROM placed p
                CROSS JOIN unnest(p.keys) AS k(composer)) u
            LEFT JOIN names n ON n.key=u.composer GROUP BY u.library_id,u.key),
        listed AS (
            SELECT p.library_id,p.key,mode() WITHIN GROUP (ORDER BY p.title) AS title,
                string_agg(DISTINCT p.title,E'\\n' ORDER BY p.title) AS spellings,p.mbid,
                count(DISTINCT p.album_id)::int AS recordings,
                count(DISTINCT coalesce(p.number::text,lower(p.movement)))::int AS movements
            FROM placed p GROUP BY p.library_id,p.key,p.mbid HAVING count(p.title)>0),
        whole AS (
            SELECT l.*,coalesce(c.keys,'{}') AS composer_keys,
                coalesce(c.names,'{}') AS composers
            FROM listed l LEFT JOIN composed_by c ON c.library_id=l.library_id AND c.key=l.key),
        fresh AS MATERIALIZED (
            SELECT whole.*,md5(ROW(key,title,spellings,mbid,composer_keys,composers,recordings,
                movements)::text)::uuid AS fingerprint FROM whole),
        gone AS (
            DELETE FROM music_work_titles w WHERE NOT EXISTS (SELECT FROM fresh f
                WHERE f.library_id=w.library_id AND f.fingerprint=w.fingerprint))
        INSERT INTO music_work_titles(library_id,fingerprint,key,title,spellings,mbid,
            composer_keys,composers,recordings,movements)
        SELECT library_id,fingerprint,key,title,spellings,mbid,composer_keys,composers,
            recordings,movements
        FROM fresh ON CONFLICT DO NOTHING"
    ))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    if people + works > 0 {
        tracing::info!(
            people,
            works,
            seconds = started.elapsed().as_secs(),
            "listed music credits"
        );
    }
    Ok(())
}
