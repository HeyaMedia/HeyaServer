//! Explicit video chapters take precedence. Cross-episode evidence must
//! still point at current files in the same season when a player reads it.
//! Stored times from public services fill what is left.
mod audio;
pub(crate) mod auto;
mod cache;
pub(crate) use cache::sweep_cache;
pub(crate) mod movie;
pub(crate) mod online;
mod segments;

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use riverqueue::{Client, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use uuid::Uuid;

use super::progress::{self, Phase, Progress, Task, Unit};

#[derive(Clone, Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Marker {
    #[schemars(extend("enum"=["intro","credits","recap","preview"]))]
    pub kind: String,
    pub start_ms: i64,
    pub end_ms: i64,
    #[schemars(extend("enum"=["chapter","chromaprint","online","blackframe"]))]
    pub origin: String,
}

fn millis(text: &Value) -> Option<i64> {
    let t = text.as_str()?.parse::<f64>().ok()?;
    (0.0..=172800.0)
        .contains(&t)
        .then(|| (t * 1000.).round() as i64)
}

/// Chapter names that mark the closing credits, in lower case.
pub(crate) const CREDITS: &[&str] = &[
    "ed",
    "credits",
    "end credits",
    "closing credits",
    "ending",
    "ending theme",
    "エンディング",
];

/// Whether a chapter name in lower case marks the preview of the next episode.
pub(crate) fn preview(name: &str) -> bool {
    matches!(
        name,
        "preview" | "next episode preview" | "next episode" | "next time" | "予告" | "次回予告"
    ) || name == "next on"
        || name.starts_with("next on ")
        || name
            .strip_prefix("episode ")
            .and_then(|rest| rest.strip_suffix(" preview"))
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether these are closing credits: nothing follows them, or only a preview.
pub(crate) fn closes(marker: &Marker, all: &[Marker], duration_ms: i64) -> bool {
    let end = all
        .iter()
        .filter(|m| m.kind == "preview" && m.end_ms >= duration_ms - 1000)
        .map(|m| m.start_ms)
        .min()
        .unwrap_or(duration_ms);
    marker.kind == "credits" && marker.end_ms >= end - 1000
}

fn chapters(probe: &Value) -> Vec<Marker> {
    let mut result = Vec::new();
    let duration = millis(&probe["format"]["duration"]).unwrap_or(i64::MAX);
    for chapter in probe["chapters"].as_array().into_iter().flatten() {
        let Some(title) = chapter["tags"]["title"].as_str() else {
            continue;
        };
        let lower = title.trim().to_lowercase();
        let kind = match lower.as_str() {
            "op" | "intro" | "opening" | "opening credits" | "opening theme" | "title sequence"
            | "オープニング" => "intro",
            name if CREDITS.contains(&name) => "credits",
            "recap" | "previously" | "previously on" | "前回のあらすじ" => "recap",
            name if preview(name) => "preview",
            _ => continue,
        };
        let (Some(start_ms), Some(end_ms)) =
            (millis(&chapter["start_time"]), millis(&chapter["end_time"]))
        else {
            continue;
        };
        if end_ms <= start_ms || end_ms > duration || start_ms == 0 && end_ms == duration {
            continue;
        }
        // A preview near the start is a trailer of something else.
        if kind == "preview" && start_ms < duration / 2 {
            continue;
        }
        result.push(Marker {
            kind: kind.into(),
            start_ms,
            end_ms,
            origin: "chapter".into(),
        });
    }
    result
}

pub async fn for_file(pool: &PgPool, file: Uuid, probe: &Value) -> sqlx::Result<Vec<Marker>> {
    let mut all = chapters(probe);
    let local = segments::read(pool, file).await?;
    let mut stored: Vec<Marker> = local;
    stored.extend(online::read(pool, file).await?);
    // Previews first: credits that run to the end stop where one starts.
    stored.sort_by_key(|marker| marker.kind != "preview");
    // A guess from the picture yields to every other source.
    stored.extend(segments::guessed(pool, file).await?);
    for mut marker in stored {
        // Stored credits often run to the end, across a preview chapter.
        if marker.kind == "credits"
            && let Some(preview) = all.iter().find(|c| {
                c.kind == "preview" && c.start_ms > marker.start_ms && c.start_ms < marker.end_ms
            })
        {
            marker.end_ms = preview.start_ms;
        }
        if all.iter().all(|c| {
            c.kind != marker.kind && (c.end_ms <= marker.start_ms || c.start_ms >= marker.end_ms)
        }) {
            all.push(marker);
        }
    }
    all.sort_unstable_by_key(|m| m.start_ms);
    Ok(all)
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "detect_markers")]
pub struct Detect {
    id: Uuid,
    /// Set on the jobs that a library queues by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    season: Option<Uuid>,
    /// A digest of that season's files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    files: Option<String>,
}
pub struct Detector(pub PgPool);

pub async fn queue(pool: &PgPool, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<i64> {
    let active: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM libraries WHERE id = $1 AND removed_at IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    ensure!(active.is_some(), "marker_library_unavailable");
    let jobs = Client::builder(pool.clone()).build()?;
    let job = Detect {
        id,
        season: None,
        files: None,
    };
    let job = insert(&jobs, tx, job, 1).await?;
    // Only a person asks for a whole library.
    crate::scheduler::window::request(&mut **tx, job).await?;
    Ok(job)
}

async fn insert(
    jobs: &Client,
    tx: &mut Transaction<'_, Postgres>,
    job: Detect,
    priority: i16,
) -> Result<i64> {
    let library = job.id;
    let result = jobs
        .insert(job)
        .opts(
            super::options()
                .with_queue("markers")
                .with_priority(priority)
                .with_max_attempts(3),
        )
        .tx(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO task_runs (job_key, library_id, task, started_at)
         VALUES ($1, $2, 'detect_markers', NULL) ON CONFLICT (job_key) DO NOTHING",
    )
    .bind(result.id())
    .bind(library)
    .execute(&mut **tx)
    .await?;
    Ok(result.id())
}

/// Store whether a TV or anime library queues detection by itself.
pub(crate) async fn set_automatic(
    conn: &mut sqlx::PgConnection,
    library: Uuid,
    enabled: bool,
) -> Result<()> {
    let value = if enabled { "true" } else { "false" };
    super::volume::paths::set(conn, library, None, "marker_detection", value).await
}

struct Run {
    job: i64,
    started_at: DateTime<Utc>,
}

impl Run {
    async fn start(pool: &PgPool, job: &Job<Detect>) -> Result<Option<Self>> {
        let started_at = sqlx::query_scalar(
            "UPDATE task_runs history SET started_at = clock_timestamp(), finished_at = NULL,
                outcome = NULL, summary = NULL, processed_count = 0, reused_count = 0,
                failed_count = 0, detected_count = 0
             FROM libraries library
             WHERE history.job_key = $1 AND history.task = 'detect_markers'
               AND history.library_id = $2 AND library.id = history.library_id
               AND library.removed_at IS NULL
             RETURNING history.started_at",
        )
        .bind(job.id())
        .bind(job.args.id)
        .fetch_optional(pool)
        .await?;
        Ok(started_at.map(|started_at| Self {
            job: job.id(),
            started_at,
        }))
    }

    async fn processed(&self, pool: &PgPool, reused: bool, failed: bool) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE task_runs SET processed_count = processed_count + 1,
                reused_count = reused_count + $3, failed_count = failed_count + $4
             WHERE job_key = $1 AND started_at = $2 AND finished_at IS NULL",
        )
        .bind(self.job)
        .bind(self.started_at)
        .bind(i64::from(reused))
        .bind(i64::from(failed))
        .execute(pool)
        .await?;
        ensure!(updated.rows_affected() == 1, "marker_run_changed");
        Ok(())
    }

    async fn detected(&self, pool: &PgPool, count: i64) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE task_runs SET detected_count = detected_count + $3
             WHERE job_key = $1 AND started_at = $2 AND finished_at IS NULL",
        )
        .bind(self.job)
        .bind(self.started_at)
        .bind(count)
        .execute(pool)
        .await?;
        Ok(())
    }

    async fn finish(&self, pool: &PgPool, outcome: &str) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE task_runs SET finished_at = greatest(clock_timestamp(), started_at),
                outcome = $3, summary = $4
             WHERE job_key = $1 AND started_at = $2 AND finished_at IS NULL",
        )
        .bind(self.job)
        .bind(self.started_at)
        .bind(outcome)
        .bind((outcome == "failed").then_some("Marker detection failed"))
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[derive(PartialEq, Eq, sqlx::FromRow)]
struct Episode {
    id: Uuid,
    library_path_id: Uuid,
    path: String,
    content_stamp: String,
    number: i32,
    duration_ms: i64,
}

type Evidence<'a> = BTreeMap<(Uuid, String), (&'a Episode, &'a Episode, Marker)>;

fn record<'a>(evidence: &mut Evidence<'a>, file: &'a Episode, peer: &'a Episode, marker: Marker) {
    let key = (file.id, marker.kind.clone());
    if let Some((_, _, previous)) = evidence.get(&key)
        && previous.end_ms - previous.start_ms >= marker.end_ms - marker.start_ms
    {
        return;
    }
    evidence.insert(key, (file, peer, marker));
}

async fn season(pool: &PgPool, season: Uuid, run: &Run) -> Result<i32> {
    let rows = segments::episodes(pool, season, false).await?;
    if rows.len() < 2 {
        return Ok(0);
    }
    let mut previous: VecDeque<(&Episode, Arc<audio::Signature>)> = VecDeque::new();
    let mut evidence = Evidence::new();
    let mut failed = 0;
    for episode in &rows {
        // Storage that went away ends the run here, to be taken up again.
        let result = match audio::signature(pool, episode).await {
            Err(error) if super::volume::unreachable(&error) => return Err(error),
            result => result,
        };
        run.processed(pool, matches!(result, Ok((_, true))), result.is_err())
            .await?;
        let signature = match result {
            Ok((signature, _)) => signature,
            Err(error) => {
                tracing::warn!(file_id=%episode.id, error=%format!("{error:#}"), "could not read episode audio");
                failed += 1;
                continue;
            }
        };
        let current = Arc::new(signature);
        for (reference, other) in &previous {
            if reference.number == episode.number
                || reference.content_stamp == episode.content_stamp
            {
                continue;
            }
            let (left, right) = (current.clone(), other.clone());
            let matches =
                tokio::task::spawn_blocking(move || audio::compare(&left, &right)).await?;
            for (here, there) in matches {
                if here.end_ms <= episode.duration_ms && there.end_ms <= reference.duration_ms {
                    record(&mut evidence, episode, reference, here);
                    record(&mut evidence, reference, episode, there);
                }
            }
        }
        if previous.len() == 2 {
            previous.pop_front();
        }
        previous.push_back((episode, current));
    }
    // A disconnected mount must not erase good results from an earlier run.
    if failed > 0 {
        return Ok(failed);
    }
    let mut tx = pool.begin().await?;
    segments::replace(&mut tx, season, &rows, &evidence).await?;
    let updated = sqlx::query(
        "UPDATE task_runs SET detected_count = detected_count + $3
         WHERE job_key = $1 AND started_at = $2 AND finished_at IS NULL",
    )
    .bind(run.job)
    .bind(run.started_at)
    .bind(evidence.len() as i64)
    .execute(&mut *tx)
    .await?;
    ensure!(updated.rows_affected() == 1, "marker_run_changed");
    tx.commit().await?;
    Ok(0)
}

async fn detect(pool: &PgPool, library_id: Uuid, only: Option<Uuid>, run: &Run) -> Result<()> {
    let movies: bool = sqlx::query_scalar("SELECT kind = 'movies' FROM libraries WHERE id = $1")
        .bind(library_id)
        .fetch_one(pool)
        .await?;
    if movies {
        return movie::library(pool, library_id, run).await;
    }
    let seasons: Vec<(Uuid, String, Option<i32>)> = sqlx::query_as(
        "SELECT season.id, coalesce(series.title, season.title), number.season_number
         FROM entities season JOIN libraries library ON library.id = season.library_id
         LEFT JOIN entities series ON series.id = season.parent_id
         LEFT JOIN tv_seasons number ON number.id = season.id
         WHERE season.library_id = $1 AND season.kind = 'season' AND season.available
           AND library.removed_at IS NULL AND ($2::uuid IS NULL OR season.id = $2)
         ORDER BY season.id",
    )
    .bind(library_id)
    .bind(only)
    .fetch_all(pool)
    .await?;
    let total = seasons.len();
    let mut failures = 0;
    for (done, (id, series, number)) in seasons.into_iter().enumerate() {
        let label = number.map(|n| format!("Season {n:02}"));
        let update = Progress::new(Task::DetectMarkers, Some(library_id), Phase::Detecting)
            .named(&series, label.as_deref())
            .count(done, total, Unit::Seasons);
        progress::report(pool, update).await;
        failures += season(pool, id, run).await?;
    }
    ensure!(failures == 0, "marker_source_unavailable");
    Ok(())
}

impl Worker<Detect> for Detector {
    type Error = anyhow::Error;
    fn timeout(&self, _: &Job<Detect>) -> WorkerTimeout {
        crate::jobs::settings::timeout("detect_markers")
    }
    async fn work(&self, ctx: WorkContext, job: Job<Detect>) -> Result<WorkOutcome> {
        if let Some(wait) =
            crate::scheduler::window::hold(&self.0, Some(&job.row.queue), job.id()).await?
        {
            return Ok(WorkOutcome::Snooze(wait));
        }
        let Some(run) = Run::start(&self.0, &job).await? else {
            return Ok(WorkOutcome::Cancel);
        };
        let (outcome, result) = tokio::select! {
            _ = ctx.cancellation_token().cancelled() => {
                // A restart must run the job again. River still cancels it
                // when an administrator asked for that.
                let asked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM river_job WHERE id=$1 AND metadata ? 'cancel_attempted_at')",
                )
                .bind(job.id())
                .fetch_one(&self.0)
                .await?;
                let outcome = if asked { "cancelled" } else { "interrupted" };
                (outcome, Err(super::interrupted()))
            }
            result = detect(&self.0, job.args.id, job.args.season, &run) => match result {
                Ok(()) => ("completed", Ok(WorkOutcome::Complete)),
                // No failed attempt.
                Err(error) if super::volume::unreachable(&error) => (
                    "interrupted",
                    Ok(WorkOutcome::Snooze(std::time::Duration::from_secs(60))),
                ),
                Err(error) => ("failed", Err(error)),
            }
        };
        let finished = run.finish(&self.0, outcome).await;
        result.and_then(|outcome| finished.map(|()| outcome).map_err(Into::into))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_named_chapters_with_valid_boundaries() {
        let input = serde_json::json!({"format":{"duration":"120"},"chapters":[
            {"start_time":"1.0","end_time":"12.34","tags":{"title":"OP"}},
            {"start_time":"12.34","end_time":"25.1","tags":{"title":"Recap"}},
            {"start_time":"30","end_time":"40","tags":{"title":"Opening the door"}},
            {"start_time":"111.3","end_time":"120.1","tags":{"title":"Credits"}},
            {"start_time":"93","end_time":"115","tags":{"title":"エンディング"}}
        ]});
        let result = chapters(&input);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].kind, "intro");
        assert_eq!(result[0].end_ms, 12340);
        assert_eq!(result[2].kind, "credits");
        assert_eq!(result[2].start_ms, 93000);
    }
}
