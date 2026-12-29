//! Explicit video chapters take precedence. Cross-episode evidence must
//! still point at current files in the same season when a player reads it.
//! With online lookups on, a run asks public services first and makes only what
//! they do not have. Their times also fill what is left when a file plays.
mod cache;
#[cfg(feature = "testing")]
pub use cache::sweep;
pub use cache::sweep_cache;
pub mod online;
mod segments;
pub use segments::EVIDENCE_VERSION;

use anyhow::{Result, ensure};
use riverqueue::{Client, JobArgs};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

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

/// Chapter names that mark the intro, in lower case.
const INTRO: &[&str] = &[
    "op",
    "intro",
    "opening",
    "opening credits",
    "opening theme",
    "title sequence",
    "オープニング",
];

/// Chapter names that mark the closing credits, in lower case.
pub const CREDITS: &[&str] = &[
    "ed",
    "credits",
    "end credits",
    "closing credits",
    "ending",
    "ending theme",
    "エンディング",
];

/// Whether a chapter name in lower case marks the preview of the next episode.
pub fn preview(name: &str) -> bool {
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
pub fn closes(marker: &Marker, all: &[Marker], duration_ms: i64) -> bool {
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
            name if INTRO.contains(&name) => "intro",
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

/// Where the videos of a library have intro or credits times from. A video
/// counts once, at the first source that a player would take.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct Coverage {
    library_id: Uuid,
    videos: i64,
    /// Named chapters in the file.
    chapters: i64,
    /// Found on this server, from the sound or the picture.
    detected: i64,
    /// Given by online services.
    online: i64,
}

pub async fn coverage(pool: &PgPool) -> sqlx::Result<Vec<Coverage>> {
    sqlx::query_as(
        "WITH marked AS (
             SELECT file_id, bool_or(kind='chapter') AS chapters,
                    bool_or(kind<>'chapter' AND source='local') AS detected
             FROM segments
             WHERE owner='file' AND kind IN ('intro','credits')
                OR kind='chapter' AND lower(btrim(title))=ANY($1||$2)
             GROUP BY file_id
         )
         SELECT l.id AS library_id, count(f.id) AS videos,
                count(*) FILTER (WHERE m.chapters) AS chapters,
                count(*) FILTER (WHERE NOT m.chapters AND m.detected) AS detected,
                count(*) FILTER (WHERE NOT m.chapters AND NOT m.detected) AS online
         FROM libraries l
         LEFT JOIN library_files f ON f.library_id=l.id AND f.class='primary' AND f.status='ok'
         LEFT JOIN marked m ON m.file_id=f.id
         WHERE l.removed_at IS NULL AND l.kind IN ('tv','anime','movies')
         GROUP BY l.id ORDER BY l.name, l.id",
    )
    .bind(INTRO)
    .bind(CREDITS)
    .fetch_all(pool)
    .await
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "detect_markers")]
pub struct Detect {
    pub id: Uuid,
    /// Set on the jobs that a library queues by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season: Option<Uuid>,
    /// A digest of that season's files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<String>,
}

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

pub async fn insert(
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
        "INSERT INTO task_runs(record_type,id,added_count,changed_count,missing_count,failed_count,
         processed_count,reused_count,detected_count,online_count,queued_at,manual,job_key, library_id, task, started_at)
         VALUES ('task',uuidv7(),0,0,0,0,0,0,0,0,now(),false,$1, $2, 'detect_markers', NULL) ON CONFLICT (job_key) DO NOTHING",
    )
    .bind(result.id())
    .bind(library)
    .execute(&mut **tx)
    .await?;
    Ok(result.id())
}

/// Store whether a TV or anime library queues detection by itself.
pub async fn set_automatic(
    conn: &mut sqlx::PgConnection,
    library: Uuid,
    enabled: bool,
) -> Result<()> {
    let value = if enabled { "true" } else { "false" };
    super::volume::paths::set(conn, library, None, "marker_detection", value).await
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
