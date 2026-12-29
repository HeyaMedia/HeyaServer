//! Intro, credits, recap and preview times from public services, looked up when a file
//! plays, and before a library run makes markers here. A lookup tells these
//! services the title and this server's address. New servers start with it on.
mod anime;
mod gate;
mod sources;

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

use super::{CREDITS, INTRO, Marker};
use gate::{Pace, Unanswered};

pub const SETTING: &str = "online_markers";

/// A library run waits this long by itself, for a service that asks for it.
const PAUSE: Duration = Duration::from_secs(60);

/// The longest time that the start of playback waits for a lookup, from the
/// moment when it began.
const PATIENCE: Duration = Duration::from_millis(300);

/// A test on a busy machine sets a longer one, in a build for development.
fn patience() -> Duration {
    static SET: LazyLock<Option<u64>> = LazyLock::new(|| {
        let set = std::env::var("HEYA_TEST_MARKER_PATIENCE_MS").ok()?;
        set.parse().ok().filter(|_| cfg!(debug_assertions))
    });
    SET.map_or(PATIENCE, Duration::from_millis)
}

/// A channel that closes when its lookup ends, and when that one began.
type Ends = (watch::Receiver<()>, Instant);

static RUNNING: LazyLock<Mutex<HashMap<Uuid, Ends>>> = LazyLock::new(Mutex::default);

struct Running(Uuid);

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().remove(&self.0);
    }
}

pub async fn enabled(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
    )
    .bind(SETTING)
    .fetch_one(pool)
    .await
}

/// Turn lookups on for a new server, together with its first administrator.
pub async fn start_enabled(conn: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,'true')
         ON CONFLICT (account_id,key) DO NOTHING",
    )
    .bind(SETTING)
    .execute(conn)
    .await?;
    Ok(())
}

/// Look one file up for a library run. A time says that a service has to be
/// asked later, because its allowance is used up.
pub async fn look(pool: &PgPool, file: Uuid) -> sqlx::Result<Option<Instant>> {
    let mut later = lookup(pool, file, Pace::Run).await?;
    for _ in 0..3 {
        let Some(until) = later.filter(|&until| until <= Instant::now() + PAUSE) else {
            break;
        };
        tokio::time::sleep_until(until.into()).await;
        later = lookup(pool, file, Pace::Run).await?;
    }
    Ok(later)
}

/// The intros and credits that files have without any work here. The flag says
/// that a service gave the times. Otherwise a chapter does.
pub async fn known(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<HashMap<(Uuid, String), bool>> {
    let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT s.file_id,
                CASE WHEN s.kind<>'chapter' THEN s.kind
                     WHEN lower(btrim(s.title))=ANY($2) THEN 'intro' ELSE 'credits' END,
                bool_and(s.source<>'local')
         FROM segments s JOIN library_files f ON f.id=s.file_id
         WHERE s.owner='file' AND s.file_id=ANY($1) AND s.end_ms>s.start_ms AND s.end_ms<=f.duration_ms
           AND (s.kind='chapter' AND lower(btrim(s.title))=ANY($2||$3)
                    AND NOT (s.start_ms=0 AND s.end_ms=f.duration_ms)
                OR s.kind IN ('intro','credits') AND s.source<>'local'
                    AND s.detection_signature=f.content_stamp)
         GROUP BY 1,2",
    )
    .bind(files)
    .bind(INTRO)
    .bind(CREDITS)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(file, kind, online)| ((file, kind), online))
        .collect())
}

/// Look the file up when that is due. Wait a short time for the result, then
/// leave the lookup to finish in the background.
pub async fn refresh(pool: &PgPool, file: Uuid) {
    let (mut done, began) = start(pool, file);
    let _ = tokio::time::timeout_at((began + patience()).into(), done.changed()).await;
}

/// Look up a file that plays soon, without waiting.
pub fn prefetch(pool: &PgPool, file: Uuid) {
    start(pool, file);
}

fn start(pool: &PgPool, file: Uuid) -> Ends {
    let mut running = RUNNING.lock().unwrap();
    if let Some(done) = running.get(&file) {
        return done.clone();
    }
    let (sender, done) = watch::channel(());
    let ends = (done, Instant::now());
    running.insert(file, ends.clone());
    let pool = pool.clone();
    tokio::spawn(async move {
        // Locals drop in reverse order: the entry goes before the waiters wake.
        let _sender = sender;
        let _running = Running(file);
        if let Err(error) = lookup(&pool, file, Pace::Play).await {
            tracing::warn!(%error, "online marker lookup could not use the database");
        }
    });
    ends
}

#[derive(sqlx::FromRow)]
struct Target {
    stamp: String,
    duration_ms: i64,
    /// The movie or the series that carries the provider IDs.
    work: Uuid,
    anime: bool,
    tvdb_order: bool,
    season: Option<i32>,
    episode: Option<i32>,
    /// The file holds more than one episode.
    shared: bool,
}

/// The file as a movie or episode, when its last check is too old.
async fn due(pool: &PgPool, file: Uuid) -> sqlx::Result<Option<Target>> {
    sqlx::query_as(
        "SELECT f.content_stamp AS stamp, f.duration_ms,
                coalesce(season_item.parent_id, e.id) AS work,
                coalesce(series.anime, false) AS anime,
                coalesce(series.episode_order='thexem', false) AS tvdb_order,
                tvdb.season,
                tvdb.number AS episode,
                (SELECT count(*) > 1 FROM entity_files other
                 JOIN entities o ON o.id=other.entity_id AND o.kind='episode'
                 WHERE other.file_id=f.id) AS shared
         FROM library_files f
         JOIN entity_files link ON link.file_id=f.id
         JOIN entities e ON e.id=link.entity_id AND e.kind IN ('movie','episode')
         LEFT JOIN entities season_item ON season_item.id=e.parent_id AND e.kind='episode'
         LEFT JOIN entity_specs season ON season.kind='season' AND season.id=season_item.id
         LEFT JOIN entity_specs episode ON episode.kind='episode' AND episode.id=e.id
         LEFT JOIN tvdb_episodes tvdb ON tvdb.id=e.id
         LEFT JOIN entity_specs series ON series.kind='series' AND series.id=season_item.parent_id
         WHERE f.id=$1 AND f.class='primary' AND f.duration_ms>0
           -- Times for a whole movie do not fit one part of it.
           AND (e.kind='movie' AND NOT EXISTS (SELECT FROM entity_files part
                    WHERE part.entity_id=e.id AND part.part_number<>link.part_number)
                OR season_item.parent_id IS NOT NULL AND season.id IS NOT NULL
                    AND episode.id IS NOT NULL)
           AND (f.markers_checked_at IS NULL OR f.markers_checked_at < now() - CASE
                WHEN f.markers_check_failed THEN interval '1 hour'
                WHEN EXISTS (SELECT FROM segments s WHERE s.owner='file' AND s.file_id=f.id
                    AND s.source<>'local' AND s.detection_signature=f.content_stamp)
                    THEN interval '30 days'
                ELSE interval '7 days' END)
         ORDER BY season.season_number, episode.episode_number, e.id
         LIMIT 1",
    )
    .bind(file)
    .fetch_optional(pool)
    .await
}

/// A time says that nothing was asked, and when it can be.
async fn lookup(pool: &PgPool, file: Uuid, pace: Pace) -> sqlx::Result<Option<Instant>> {
    if !enabled(pool).await? {
        return Ok(None);
    }
    let Some(target) = due(pool, file).await? else {
        return Ok(None);
    };
    // The matched provider value has the highest ordinal.
    let ids: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (key) key, value FROM entity_fields
         WHERE field_type='detail' AND entity_id=$1 AND key IN ('tmdb','imdb','tvdb','anidb')
         ORDER BY key, ordinal DESC",
    )
    .bind(target.work)
    .fetch_all(pool)
    .await?;
    let work = sources::Work {
        ids: sources::Ids::new(&ids),
        anime: target.anime,
        episode: target.season.zip(target.episode),
        tvdb_order: target.tvdb_order,
        duration_ms: target.duration_ms,
    };
    // Wait for metadata. An unmatched title is not a finished check.
    if !work.usable() {
        return Ok(None);
    }
    let mut found = match sources::fetch(&work, pace).await {
        Ok(found) => Some(found),
        Err(Unanswered::Failed) => None,
        Err(Unanswered::Later(until)) => return Ok(Some(until)),
    };
    // Credits and previews of the first episode end in the middle of a shared file.
    if target.shared
        && let Some(found) = &mut found
    {
        found.retain(|segment| !matches!(segment.kind, "credits" | "preview"));
    }
    save(pool, file, &target.stamp, found).await?;
    Ok(None)
}

/// Keep the result of one lookup. `None` is a failure, which keeps old rows.
async fn save(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    found: Option<Vec<sources::Segment>>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let current: Option<String> =
        sqlx::query_scalar("SELECT content_stamp FROM library_files WHERE id=$1 FOR NO KEY UPDATE")
            .bind(file)
            .fetch_optional(&mut *tx)
            .await?;
    // The file changed during the lookup.
    if current.as_deref() != Some(stamp) {
        return Ok(());
    }
    let failed = found.is_none();
    let mut lost = false;
    if let Some(found) = found {
        let before: Vec<String> = sqlx::query_scalar(
            "DELETE FROM segments WHERE owner='file' AND file_id=$1 AND source<>'local' RETURNING kind",
        )
        .bind(file)
        .fetch_all(&mut *tx)
        .await?;
        lost = before.iter().any(|kind| {
            matches!(kind.as_str(), "intro" | "credits")
                && found.iter().all(|segment| segment.kind != kind)
        });
        for segment in found {
            sqlx::query(
                "INSERT INTO segments(owner,id,file_id,kind,ordinal,start_ms,end_ms,detection_signature,source)
                 VALUES ('file',uuidv7(),$1,$2,1,$3,$4,$5,$6)",
            )
            .bind(file)
            .bind(segment.kind)
            .bind(segment.start_ms)
            .bind(segment.end_ms)
            .bind(stamp)
            .bind(segment.source.name())
            .execute(&mut *tx)
            .await?;
        }
    }
    // A run left out what the services had. Without them it has to look again.
    sqlx::query(
        "UPDATE library_files SET markers_checked_at=now(), markers_check_failed=$2,
                markers_detected_stamp=CASE WHEN NOT $3 THEN markers_detected_stamp END
         WHERE id=$1",
    )
    .bind(file)
    .bind(failed)
    .bind(lost)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Stored online markers of the current file contents.
pub(super) async fn read(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<Marker>> {
    sqlx::query_as(
        "SELECT s.kind, s.start_ms, s.end_ms, 'online' AS origin
         FROM segments s JOIN library_files f ON f.id=s.file_id
         WHERE s.owner='file' AND s.file_id=$1 AND s.source<>'local' AND s.detection_signature=f.content_stamp
           AND (f.duration_ms IS NULL OR s.end_ms<=f.duration_ms)
         ORDER BY s.start_ms, s.kind",
    )
    .bind(file)
    .fetch_all(pool)
    .await
}
