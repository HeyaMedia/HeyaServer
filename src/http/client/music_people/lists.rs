//! Keep the rows of the Credits page equal to the credits. One pass reads all
//! credits, which takes seconds, so it runs only after they changed.
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

static EDITED: Notify = Notify::const_new();
const LOOK: Duration = Duration::from_secs(5 * 60);
/// While credits keep changing, a pass runs this often at most.
const BETWEEN: Duration = Duration::from_secs(30 * 60);
const JOB: &str = "music_credits_page";

/// Someone changed the library by hand and expects to see it.
pub(crate) fn edited() {
    EDITED.notify_one();
}

pub(crate) async fn follow(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let mut asked = false;
    // A start has enough to do. The rows of the last pass are still there.
    tokio::select! {
        () = stop.cancelled() => return Ok(()),
        () = tokio::time::sleep(Duration::from_secs(60)) => {}
    }
    loop {
        if let Err(error) = look(&pool, asked).await {
            tracing::warn!(%error, "could not list the music credits");
        }
        asked = false;
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(LOOK) => {}
            () = EDITED.notified() => {
                asked = true;
                // One edit is often followed by more.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Run a pass if someone asked, or if something changed and the last pass is
/// old enough. One runs each day whatever the counts say.
async fn look(pool: &PgPool, asked: bool) -> sqlx::Result<()> {
    // Grows or shrinks with the credits, the works and what can be played.
    let changes: i64 = sqlx::query_scalar(
        "SELECT (SELECT coalesce(sum(n_tup_ins+n_tup_upd+n_tup_del),0)::bigint
                 FROM pg_stat_user_tables
                 WHERE relname IN ('music_contributors','music_works'))
             +(SELECT count(*) FROM entities WHERE NOT available AND kind IN ('album','track'))
             +(SELECT count(*) FROM libraries WHERE removed_at IS NOT NULL)",
    )
    .fetch_one(pool)
    .await?;
    let due: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM background_rounds WHERE job=$1
             AND marked_at>now()-interval '1 day'
             AND (changes=$2 OR marked_at>now()-make_interval(secs=>$3)))",
    )
    .bind(JOB)
    .bind(changes)
    // A pass must not miss its turn by the seconds that the last one took.
    .bind((BETWEEN - LOOK / 2).as_secs_f64())
    .fetch_one(pool)
    .await?;
    if !(asked || due) {
        return Ok(());
    }
    let started: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await?;
    pass(pool).await?;
    sqlx::query(
        "INSERT INTO background_rounds(job,marked_at,sweep_started_at,changes)
         VALUES($1,$2,$2,$3) ON CONFLICT(job) DO UPDATE
         SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at,
             changes=excluded.changes",
    )
    .bind(JOB)
    .bind(started)
    .bind(changes)
    .execute(pool)
    .await?;
    Ok(())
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
