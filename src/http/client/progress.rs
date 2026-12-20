//! Account progress and episode selection. Only return IDs in the current grants.
mod music;
mod video;

use super::*;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};

pub(super) const EPISODES: &str = include_str!("episode_progress.sql");

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum NextItem {
    Chapter(reading::NextChapter),
    Episode(NextEpisode),
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct NextEpisode {
    pub(super) id: Uuid,
    playable: bool,
    kind: String,
    title: String,
    pub(super) season: Option<i32>,
    pub(super) number: Option<i32>,
    pub(super) position: i64,
    unit: String,
    duration_ms: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Summary {
    root: Uuid,
    total: i64,
    watched: i64,
    started: i64,
    fraction: f64,
    viewed: Option<DateTime<Utc>>,
    hidden: Option<bool>,
    #[sqlx(flatten)]
    next: NextEpisode,
}

pub(super) async fn decorate(pool: &PgPool, user: Uuid, items: &mut [Item]) -> sqlx::Result<()> {
    video::decorate(pool, user, items).await?;
    let mut groups = HashMap::new();
    for row in items {
        if matches!(row.kind.as_str(), "tv" | "anime" | "season") {
            row.playable = Some(false);
            row.finished = Some(false);
            row.watch_state = Some("unwatched".into());
            row.total_count = Some(0);
            row.watched_count = Some(0);
            row.started_count = Some(0);
            groups.insert(row.id, row);
        } else if row.watch_state.is_some() {
            let done = row.finished.unwrap_or(false);
            let position = row.position.unwrap_or_default();
            row.finished = Some(done);
            let unknown =
                row.kind == "movie" && row.progress_at.is_some() && row.position.is_none();
            row.resume_position = if unknown && !done {
                None
            } else {
                Some(
                    if done || (matches!(row.kind.as_str(), "movie" | "episode") && position < 1000)
                    {
                        0
                    } else {
                        position
                    },
                )
            };
            row.progress_fraction = if done {
                Some(1.0)
            } else if unknown {
                None
            } else if position == 0 {
                Some(0.0)
            } else if row.unit.as_deref() == Some("ms") {
                row.duration_ms
                    .filter(|d| *d > 0)
                    .map(|d| (position as f64 / d as f64).min(1.0))
            } else {
                None
            };
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    let sql = concat!(
        "WITH viewer AS (SELECT $1::uuid account_id),
        roots AS (SELECT b.id,b.library_id,b.kind FROM browse_item b
          JOIN library_access a USING(library_id) WHERE a.account_id=$1 AND b.id=ANY($2)),
        ",
        include_str!("episode_progress.sql"),
        "
        SELECT g.*, b.id,b.kind,b.title,s.number AS season,e.number, 'ms'::text AS unit,
            EXISTS(SELECT FROM media_source m JOIN library_file f ON f.id=m.file_id
                   WHERE m.item_id=b.id AND f.library_id=b.library_id AND NOT f.retired
                     AND f.missing_since IS NULL AND NOT (f.probe ? 'error')
                     AND f.probe->>'encrypted' IS DISTINCT FROM 'true') AS playable,
            coalesce(b.duration_ms,b.runtime_ms) AS duration_ms,
            CASE WHEN NOT p.finished AND p.position>=1000 THEN p.position ELSE 0 END AS position
        FROM episode_summary g JOIN browse_item b ON b.id=g.next_id
        JOIN media_item e ON e.id=b.id JOIN media_item s ON s.id=e.parent_id
        LEFT JOIN media_progress p ON p.item_id=e.id AND p.account_id=$1"
    );
    let rows = sqlx::query_as::<_, Summary>(sql)
        .bind(user)
        .bind(groups.keys().copied().collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
    for summary in rows {
        let Some(row) = groups.remove(&summary.root) else {
            continue;
        };
        let done = summary.total == summary.watched;
        row.finished = Some(done);
        row.watch_state = Some(
            if done {
                "watched"
            } else if summary.viewed.is_some() {
                "in_progress"
            } else {
                "unwatched"
            }
            .into(),
        );
        row.progress_at = summary.viewed;
        row.viewed_at = summary.viewed;
        row.continue_hidden = summary.hidden.unwrap_or(false);
        row.total_count = Some(summary.total);
        row.watched_count = Some(summary.watched);
        row.started_count = Some(summary.started);
        row.progress_fraction = Some(summary.fraction);
        row.playable = Some(summary.next.playable);
        row.next = Some(NextItem::Episode(summary.next));
    }
    Ok(())
}

// Keep the shelf and its counts in one snapshot, including the next unseen
// episode of an unfinished show. Only expand series with account activity.
// Every page of the shelf ranks the same way, so pages neither repeat nor skip.
pub(super) async fn continuing(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    totals: &mut BTreeMap<String, i64>,
    kinds: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    let sql = concat!("WITH viewer AS (SELECT $1::uuid account_id),
        activity AS (
          SELECT b.id,b.kind,b.parent_id,b.library_id,p.updated_at,p.finished,p.continue_hidden,p.position,
            p.reading_state->'active'='true'::jsonb AS reading_active
          FROM media_progress p JOIN browse_item b ON b.id=p.item_id JOIN library_access a USING(library_id)
          WHERE p.account_id=$1 AND a.account_id=$1 AND b.library_id=ANY($2)
          AND (p.finished OR p.position>0 OR p.reading_state->'active'='true'::jsonb)
          AND b.kind=ANY($3)
        ), roots AS (
          SELECT DISTINCT r.id,r.library_id,r.kind FROM activity a
          JOIN browse_item s ON s.id=a.parent_id AND s.library_id=a.library_id AND s.kind='season'
          JOIN browse_item r ON r.id=s.parent_id AND r.library_id=a.library_id
          WHERE a.kind='episode'
        ), ",include_str!("episode_progress.sql"),", shelf AS (
          SELECT id,kind,updated_at FROM activity WHERE kind<>'episode' AND NOT finished AND NOT continue_hidden
            AND (position>=CASE WHEN kind='movie' THEN 1000 ELSE 1 END OR reading_active)
          UNION ALL SELECT next_id,'tv',shelf_time FROM episode_summary
            WHERE watched<total AND shelf_time IS NOT NULL AND NOT hidden
        ), results AS (SELECT id,updated_at,row_number() OVER (ORDER BY updated_at DESC,id) AS n FROM shelf)
        SELECT 'in_progress_'||kind AS key,count(*) AS total,NULL::uuid AS id,0 AS n FROM shelf GROUP BY kind
        UNION ALL SELECT NULL,0,id,n FROM results WHERE n>$4 AND n<=$4+$5 ORDER BY n");
    let rows = sqlx::query_as::<_, (Option<String>, i64, Option<Uuid>, i64)>(sql)
        .bind(user)
        .bind(libs)
        .bind(kinds)
        .bind(offset)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    let mut ids = Vec::new();
    for (key, count, id, _) in rows {
        if let Some(key) = key {
            totals.insert(key, count);
        }
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(ids)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ReturnItem {
    /// Return the updated item, including the account's resume decision.
    #[serde(default)]
    return_item: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct WatchedItem {
    #[serde(flatten)]
    item: Item,
    #[serde(flatten)]
    change: crate::http::bulk::Change,
}

pub(super) async fn response(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    requested: ReturnItem,
    change: Option<crate::http::bulk::Change>,
) -> Result<Response, ApiError> {
    if !requested.return_item {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let mut row: Item = sqlx::query_as(visible!("AND i.id=$2"))
        .bind(user)
        .bind(id)
        .fetch_one(pool)
        .await?;
    display::decorate(pool, user, std::slice::from_mut(&mut row), false).await?;
    Ok(match change {
        Some(change) => Json(WatchedItem { item: row, change }).into_response(),
        None => Json(row).into_response(),
    })
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Progress {
    pub(super) position: i64,
    /// ms for audio and video, chapter for EPUB, page for PDF and CBZ.
    #[serde(default)]
    pub(super) unit: String,
    #[serde(default)]
    pub(super) finished: bool,
    /// UTC observation time for reconnects. A newer saved position takes precedence.
    pub(super) observed_at: Option<DateTime<Utc>>,
    /// The playing source. A different edition can have different marker times.
    pub(super) file_id: Option<Uuid>,
    /// The playback session that authorized this video or track observation.
    playback_id: Option<Uuid>,
    /// Cumulative audible milliseconds on this music deck, excluding pauses and seeks.
    listened_ms: Option<i64>,
    /// A chapter on an audiobook. The position is relative to this chapter.
    pub(super) chapter_id: Option<Uuid>,
    /// Canonical EPUB section path and within-section fraction.
    pub(super) locator: Option<reading::Locator>,
}

pub(super) async fn save(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ReturnItem>,
    Json(mut p): Json<Progress>,
) -> Result<Response, ApiError> {
    let kind: String = sqlx::query_scalar(
        "SELECT i.kind FROM media_item i JOIN library_access a USING(library_id)
        WHERE i.id=$1 AND a.account_id=$2 AND available",
    )
    .bind(id)
    .bind(session.user)
    .fetch_one(&pool)
    .await?;
    if kind == "audiobook" && p.chapter_id.is_some() && p.unit.is_empty() {
        p.unit = "ms".into();
    }
    let valid = match kind.as_str() {
        "book" => matches!(p.unit.as_str(), "page" | "chapter" | "character"),
        "movie" | "episode" | "track" | "audiobook" => p.unit == "ms",
        _ => false,
    };
    let video = matches!(kind.as_str(), "movie" | "episode");
    if !valid
        || p.position < 0
        || (kind != "audiobook" && p.chapter_id.is_some())
        || (kind != "book" && p.locator.is_some())
        || (kind != "track" && p.listened_ms.is_some())
        || (!video && kind != "track" && p.playback_id.is_some())
    {
        return Err(invalid());
    }
    if matches!(kind.as_str(), "book" | "audiobook") {
        return reading::save(&pool, session.user, id, &kind, p, query).await;
    }
    if video {
        if let Some(playback) = p.playback_id {
            video::session_save(&pool, &session, id, playback, &p).await?;
        } else {
            video::legacy_save(&pool, &session, id, &p).await?;
        }
        return response(&pool, session.user, id, query, None).await;
    }
    music::save(&pool, &session, id, &p).await?;
    response(&pool, session.user, id, query, None).await
}
