//! Bounded operational activity with typed fields safe to send to administrators.
use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::library::progress::{self, Progress, Task, Unit};

#[derive(PartialEq, Serialize)]
pub(super) struct Snapshot {
    active: Vec<Entry>,
    recent: Vec<Entry>,
}

#[derive(PartialEq, Serialize)]
struct Entry {
    id: String,
    kind: &'static str,
    category: &'static str,
    state: &'static str,
    library_id: Option<Uuid>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    /// When a job that waits for a time goes on.
    #[serde(skip_serializing_if = "Option::is_none")]
    resumes_at: Option<DateTime<Utc>>,
    counts: Option<Counts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<i64>,
    error_code: Option<&'static str>,
    /// listing, verifying, inspecting or waiting.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<&'static str>,
    /// What the job is working on, from folder names inside the library:
    /// `current` is the outer folder and `detail` the inner one.
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    done: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
    /// What `done` and `total` count: folders or files.
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_seen: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog_items: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_for: Option<Uuid>,
    /// Estimated from the last ten minutes of progress, like `rate_per_minute`.
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_per_minute: Option<i64>,
}

impl Entry {
    fn new(id: String, kind: &'static str, category: &'static str, state: &'static str) -> Self {
        Self {
            id,
            kind,
            category,
            state,
            library_id: None,
            started_at: None,
            finished_at: None,
            resumes_at: None,
            counts: None,
            pending: None,
            error_code: None,
            phase: None,
            current: None,
            detail: None,
            done: None,
            total: None,
            unit: None,
            files_seen: None,
            catalog_items: None,
            waiting_for: None,
            remaining_seconds: None,
            rate_per_minute: None,
        }
    }

    /// Copy a worker's live report onto this entry. Counts the report lacks stay as they are.
    fn apply(&mut self, live: Progress) {
        self.phase = Some(live.phase.as_str());
        self.current = live.current;
        self.detail = live.detail;
        if live.done.is_some() && live.total.is_some() {
            self.done = live.done;
            self.total = live.total;
            self.unit = live.unit.map(Unit::as_str);
        }
        if live.found.is_some() {
            self.files_seen = live.found;
        }
    }

    fn pace(&mut self) {
        if let (Some(done), Some(total)) = (self.done, self.total) {
            (self.remaining_seconds, self.rate_per_minute) =
                pace((self.library_id, self.kind), done, total - done);
        }
    }
}

/// The activity kind and its category for a job or task name.
fn classify(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "library_scan" => ("library_scan", "scan"),
        "metadata_refresh" => ("metadata_refresh", "matching"),
        "metadata_matching" => ("metadata_matching", "matching"),
        "sonic_analysis" => ("sonic_analysis", "audio"),
        "track_loudness" => ("track_loudness", "audio"),
        "track_fingerprint" => ("track_fingerprint", "audio"),
        "video_keyframes" => ("video_keyframes", "job"),
        "video_trickplay" => ("video_trickplay", "job"),
        "artwork_warm" => ("artwork_warm", "job"),
        "on_screen" => ("on_screen", "job"),
        "detect_markers" => ("detect_markers", "intro"),
        "library_identify" => ("library_identify", "job"),
        "library_process" => ("library_process", "job"),
        "library_probe" => ("library_probe", "job"),
        "probe" => ("probe", "job"),
        "maintenance" => ("maintenance", "job"),
        "cleanup" => ("cleanup", "job"),
        "clean_up" => ("clean_up", "job"),
        "missing_files" => ("missing_files", "job"),
        "unused_data" => ("unused_data", "job"),
        "vacuum" => ("vacuum", "job"),
        "song_edges" => ("song_edges", "audio"),
        "unmeasured_songs" => ("unmeasured_songs", "audio"),
        _ => ("job", "job"),
    }
}

// A report this recent keeps work without a River job in the activity list.
const JOBLESS_WINDOW: Duration = Duration::from_secs(15);

#[derive(PartialEq, Serialize, sqlx::FromRow)]
struct Counts {
    added: i64,
    changed: i64,
    missing: i64,
    failed: i64,
    processed: i64,
    reused: i64,
    detected: i64,
    /// Markers that online services gave.
    online: i64,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    kind: String,
    state: String,
    library_id: Option<Uuid>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    resumes_at: Option<DateTime<Utc>>,
    has_counts: bool,
    #[sqlx(flatten)]
    counts: Counts,
}

pub(super) async fn snapshot(conn: &mut PgConnection) -> sqlx::Result<Snapshot> {
    let rows: Vec<Row> = sqlx::query_as(
        "WITH work AS MATERIALIZED (
             SELECT j.* FROM unnest(ARRAY['running','available','retryable','pending','scheduled']::river_job_state[]) s(state)
             CROSS JOIN LATERAL (
                 SELECT id,kind,state,args,attempted_at,finalized_at,scheduled_at FROM river_job
                 WHERE state=s.state AND kind NOT IN ('listenbrainz_scrobble','lastfm_scrobble')
                 ORDER BY queue,priority,scheduled_at,id LIMIT 32
             ) j
             UNION ALL
             SELECT j.* FROM unnest(ARRAY['completed','cancelled','discarded']::river_job_state[]) s(state)
             CROSS JOIN LATERAL (
                 SELECT id,kind,state,args,attempted_at,finalized_at,scheduled_at FROM river_job
                 WHERE state=s.state AND finalized_at IS NOT NULL
                   AND kind NOT IN ('listenbrainz_scrobble','lastfm_scrobble')
                   -- A failed task shows once, until a later run succeeds.
                   AND NOT (kind='maintenance' AND state='discarded' AND EXISTS (
                       SELECT FROM river_job later WHERE later.kind='maintenance'
                         AND later.state IN ('completed','discarded') AND later.id>river_job.id
                         AND later.args=river_job.args))
                 ORDER BY finalized_at DESC LIMIT 24
             ) j
         ), recent_runs AS MATERIALIZED (
             SELECT id,task,job_key,library_id,started_at,finished_at,outcome,added_count,changed_count,
                    missing_count,failed_count,processed_count,reused_count,detected_count,online_count
             FROM task_runs WHERE record_type='task' ORDER BY id DESC LIMIT 256
         ), entries AS (
             SELECT j.id::text AS id,coalesce(t.task,CASE WHEN j.kind='maintenance'
                        THEN j.args->>'name' ELSE j.kind END,j.kind) AS kind,
                    CASE WHEN j.state='discarded' THEN 'failed'
                         WHEN j.state IN ('available','retryable','pending','scheduled') THEN 'queued'
                         ELSE coalesce(t.outcome,j.state::text) END AS state,
                    coalesce(t.library_id,l.id) AS library_id,
                    coalesce(t.started_at,j.attempted_at) AS started_at,
                    coalesce(t.finished_at,j.finalized_at) AS finished_at,
                    (t.started_at IS NOT NULL AND t.library_id IS NOT NULL AND t.task IN ('library_scan','detect_markers'))
                    OR coalesce(t.outcome='completed' AND t.task IN ('library_scan','metadata_refresh','sonic_analysis','cleanup'),false)
                    AS has_counts,
                    t.added_count,t.changed_count,t.missing_count,t.failed_count,
                    t.processed_count,t.reused_count,t.detected_count,t.online_count,
                    CASE WHEN j.state='scheduled' AND j.scheduled_at>now()+interval '1 minute'
                         THEN j.scheduled_at END AS resumes_at
             FROM work j LEFT JOIN task_runs t ON t.record_type='task' AND t.job_key=j.id
             LEFT JOIN libraries l ON l.removed_at IS NULL AND l.id=CASE
                 WHEN j.kind IN ('library_scan','library_identify','library_process','library_probe','sonic_analysis','detect_markers','track_loudness','track_fingerprint','video_keyframes','video_trickplay','artwork_warm','on_screen')
                 AND coalesce(j.args->>'library_id',j.args->>'id') ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
                 THEN coalesce(j.args->>'library_id',j.args->>'id')::uuid END
             UNION ALL
             SELECT id::text,task,coalesce(outcome,CASE WHEN started_at IS NULL THEN 'queued' ELSE 'running' END),
                    library_id,started_at,finished_at,
                    (started_at IS NOT NULL AND library_id IS NOT NULL AND task IN ('library_scan','detect_markers'))
                    OR coalesce(outcome='completed' AND task IN ('library_scan','metadata_refresh','sonic_analysis','cleanup'),false),
                    added_count,changed_count,missing_count,failed_count,processed_count,reused_count,detected_count,
                    online_count,NULL::timestamptz
             FROM recent_runs t WHERE t.job_key IS NULL OR NOT EXISTS (SELECT FROM river_job j WHERE j.id=t.job_key)
         ), bounded AS (
             (SELECT * FROM entries WHERE state IN ('running','queued')
              ORDER BY (state='running') DESC,started_at DESC NULLS LAST,id DESC LIMIT 32)
             UNION ALL
             (SELECT * FROM entries WHERE state NOT IN ('running','queued')
              ORDER BY finished_at DESC NULLS LAST,id DESC LIMIT 24)
         )
         SELECT id,kind,state,library_id,started_at,finished_at,has_counts,
                coalesce(added_count,0) AS added,coalesce(changed_count,0) AS changed,
                coalesce(missing_count,0) AS missing,coalesce(failed_count,0) AS failed,
                coalesce(processed_count,0) AS processed,coalesce(reused_count,0) AS reused,
                coalesce(detected_count,0) AS detected,coalesce(online_count,0) AS online,resumes_at
         FROM bounded ORDER BY (state='running') DESC,finished_at DESC NULLS LAST,started_at DESC NULLS LAST,id DESC",
    ).fetch_all(&mut *conn).await?;

    let mut snapshot = Snapshot {
        active: Vec::new(),
        recent: Vec::new(),
    };
    for row in rows {
        let (kind, category) = classify(&row.kind);
        let state = match row.state.as_str() {
            "running" => "running",
            "queued" => "queued",
            "completed" => "completed",
            "failed" => "failed",
            "cancelled" => "cancelled",
            "interrupted" => "interrupted",
            _ => continue,
        };
        let entry = Entry {
            library_id: row.library_id,
            started_at: row.started_at,
            finished_at: row.finished_at,
            resumes_at: row.resumes_at,
            counts: row.has_counts.then_some(row.counts),
            error_code: (state == "failed").then_some("job_failed"),
            ..Entry::new(row.id, kind, category, state)
        };
        if matches!(state, "running" | "queued") {
            snapshot.active.push(entry);
        } else {
            snapshot.recent.push(entry);
        }
    }
    snapshot.recent.extend(damaged(conn).await?);
    // Describe what each library job is doing. Scans run one at a time, so a
    // queued scan waits for the running one.
    let scanning = snapshot
        .active
        .iter()
        .find(|e| e.kind == "library_scan" && e.state == "running")
        .and_then(|e| e.library_id);
    for entry in &mut snapshot.active {
        let library = entry.library_id;
        if entry.state == "queued" {
            if entry.kind == "library_scan"
                && library.is_some()
                && scanning.is_some()
                && library != scanning
            {
                entry.phase = Some("waiting");
                entry.waiting_for = scanning;
            }
            continue;
        }
        // Processing counts media files in the database. Its reports name the current folder.
        if let Some(library) = library
            && matches!(entry.kind, "library_process" | "library_probe")
        {
            let work = library_work(&mut *conn, library).await?;
            entry.phase = Some("inspecting");
            entry.done = Some((work.files - work.pending).max(0));
            entry.total = Some(work.files);
            entry.unit = Some("files");
            entry.pending = Some(work.pending);
            entry.catalog_items = Some(work.catalog_items);
        }
        match Task::of_kind(entry.kind).and_then(|task| progress::latest(library, task)) {
            Some(live) => entry.apply(live),
            // Until its first report, a scan is listing folders.
            None if entry.kind == "library_scan" => entry.phase = Some("listing"),
            None => {}
        }
        entry.pace();
    }
    let pending = waiting_lookups(conn).await?;
    if pending > 0 {
        let mut entry = Entry {
            pending: Some(pending),
            ..Entry::new(
                "metadata_matching".into(),
                "metadata_matching",
                "matching",
                "queued",
            )
        };
        if let Some(live) = progress::latest(None, Task::MetadataMatching) {
            entry.apply(live);
            entry.pace();
        }
        snapshot.active.push(entry);
    }
    // Work without a River job appears from its own recent reports.
    for live in progress::recent(JOBLESS_WINDOW) {
        let kind = live.task.as_str();
        if live.task.has_job()
            || snapshot
                .active
                .iter()
                .any(|entry| entry.kind == kind && entry.library_id == live.library_id)
        {
            continue;
        }
        let id = format!(
            "{kind}:{}",
            live.library_id.map(|id| id.to_string()).unwrap_or_default()
        );
        let mut entry = Entry {
            library_id: live.library_id,
            ..Entry::new(id, kind, classify(kind).1, "running")
        };
        entry.apply(live);
        entry.pace();
        snapshot.active.push(entry);
    }
    Ok(snapshot)
}

/// One notice for each library with songs that were found damaged in the last
/// day, however many they are. `total` counts all that the library has.
async fn damaged(conn: &mut PgConnection) -> sqlx::Result<Vec<Entry>> {
    let found: Vec<(Uuid, i64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT f.library_id,count(*),max(u.done_at) FROM steps u
         JOIN library_files f ON f.id=u.file_id AND f.content_stamp=u.stamp AND f.status='ok'
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         WHERE u.family='diagnosis' AND u.result IN ('partly','unreadable')
         GROUP BY 1 HAVING max(u.done_at)>now()-interval '1 day'",
    )
    .fetch_all(conn)
    .await?;
    let entry = |(library, songs, at): (Uuid, i64, DateTime<Utc>)| Entry {
        library_id: Some(library),
        finished_at: Some(at),
        total: Some(songs),
        ..Entry::new(
            format!("unmeasured_songs:{library}"),
            "unmeasured_songs",
            "audio",
            "failed",
        )
    };
    Ok(found.into_iter().map(entry).collect())
}

type Samples = HashMap<(Option<Uuid>, &'static str), VecDeque<(Instant, i64)>>;
static PACE: LazyLock<Mutex<Samples>> = LazyLock::new(Default::default);
const PACE_WINDOW: Duration = Duration::from_secs(600);

/// Time left and items per minute from the last ten minutes of progress.
/// Both stay empty until a minute of progress is measured.
fn pace(key: (Option<Uuid>, &'static str), done: i64, left: i64) -> (Option<i64>, Option<i64>) {
    let now = Instant::now();
    let mut all = PACE.lock().unwrap();
    let history = all.entry(key).or_default();
    // A new run starts below the last sample.
    if history.back().is_some_and(|&(_, last)| done < last) {
        history.clear();
    }
    history.retain(|(at, _)| now.duration_since(*at) < PACE_WINDOW);
    if history
        .back()
        .is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_secs(5))
    {
        history.push_back((now, done));
    }
    let Some(&(first, before)) = history.front() else {
        return (None, None);
    };
    let seconds = now.duration_since(first).as_secs_f64();
    if seconds < 60.0 || done <= before {
        return (None, None);
    }
    let per_second = (done - before) as f64 / seconds;
    (
        Some((left.max(0) as f64 / per_second).round() as i64),
        Some((per_second * 60.0).round() as i64),
    )
}

static LOOKUPS: Mutex<Option<(Instant, Duration, i64)>> = Mutex::new(None);

/// The titles that wait for their metadata, up to one more than the page shows.
async fn waiting_lookups(conn: &mut PgConnection) -> sqlx::Result<i64> {
    // Every admin connection samples activity. Spend at most one part in a
    // hundred of the time on this count, so a long queue is counted less often.
    if let Some((at, took, count)) = *LOOKUPS.lock().unwrap()
        && at.elapsed() < took * 100
    {
        return Ok(count);
    }
    let start = Instant::now();
    // Start from due requests like Job::due. The count needs no ordering and
    // should never probe metadata for every title in a library.
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
            SELECT m.entity_id FROM entity_metadata m
            WHERE m.next_retry_at<=now() AND m.match_state IN ('queued','pending','ready')
              AND (SELECT e.library_id FROM entities e WHERE e.id=m.entity_id AND e.available) = ANY(ARRAY(
                SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
                  AND c.library_path_id IS NULL AND c.key='metadata_lookups' AND c.value='true'
                WHERE l.removed_at IS NULL))
            LIMIT 10001
        ) work",
    )
    .fetch_one(conn)
    .await?;
    *LOOKUPS.lock().unwrap() = Some((Instant::now(), start.elapsed(), count));
    Ok(count)
}

/// Media inspection progress of one library. Sidecars and artwork need no
/// media probe, so they are left out of the counts.
#[derive(Clone, sqlx::FromRow)]
struct LibraryWork {
    files: i64,
    pending: i64,
    catalog_items: i64,
}

type WorkByLibrary = HashMap<Uuid, (Instant, Duration, LibraryWork)>;
// Every admin connection samples activity, so share the counts for a few seconds.
static WORK: LazyLock<Mutex<WorkByLibrary>> = LazyLock::new(Default::default);
const WORK_TTL: Duration = Duration::from_secs(5);

async fn library_work(conn: &mut PgConnection, library: Uuid) -> sqlx::Result<LibraryWork> {
    // Counting a large library takes long. Spend little of the time on it.
    if let Some((at, took, work)) = WORK.lock().unwrap().get(&library)
        && at.elapsed() < WORK_TTL.max(*took * 100)
    {
        return Ok(work.clone());
    }
    let start = Instant::now();
    let work: LibraryWork = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM library_files WHERE library_id=$1 AND status<>'missing'
              AND class IN ('primary','extra')) AS files,
            (SELECT count(*) FROM library_files f JOIN library_paths p ON p.id=f.library_path_id
              WHERE p.library_id=$1 AND f.status<>'missing' AND NOT f.rescan_needed
              AND (f.inspection_pending OR f.verification_needed)
              AND f.class IN ('primary','extra')) AS pending,
            (SELECT count(*) FROM entities WHERE library_id=$1 AND available) AS catalog_items",
    )
    .bind(library)
    .fetch_one(&mut *conn)
    .await?;
    WORK.lock()
        .unwrap()
        .insert(library, (Instant::now(), start.elapsed(), work.clone()));
    Ok(work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn damaged_songs_are_one_notice_for_a_library() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("activity_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
             INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
               SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n::text,1,now(),'primary','s','ok'
               FROM generate_series(1,5) n;
             -- Silence is no fault, and the last file was replaced since.
             INSERT INTO steps(family,parts,done_at,file_id,stamp,result,decoded_ms)
               SELECT 'diagnosis','{}',now(),md5('f'||n)::uuid,CASE n WHEN 5 THEN 'old' ELSE 's' END,
                 CASE n WHEN 1 THEN 'silent' WHEN 2 THEN 'partly' ELSE 'unreadable' END,
                 0 FROM generate_series(1,5) n;",
        )
        .execute(&pool)
        .await?;
        let mut conn = pool.acquire().await?;
        let found = damaged(&mut conn).await?;
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].kind, found[0].total),
            ("unmeasured_songs", Some(3))
        );
        sqlx::query("UPDATE steps SET done_at=now()-interval '2 days' WHERE family='diagnosis'")
            .execute(&mut *conn)
            .await?;
        assert!(damaged(&mut conn).await?.is_empty());
        Ok(())
    }
}
