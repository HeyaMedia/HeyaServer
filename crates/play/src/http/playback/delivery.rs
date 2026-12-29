//! Responses for an active playback, previews and player controls.
use super::*;
use crate::account;
use ::server::http::playback::plan::{Action, Profile};
use ::server::http::{
    admin::{self, Admin},
    client::{Identity, Session, hidden},
    files, players,
};
use axum::{
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;
type Result<T> = std::result::Result<T, ApiError>;

pub(super) mod copies;
pub(super) mod progressive;
pub async fn playlist(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = load(&pool, id, &key).await?;
    if live.plan.action == Action::Direct || live.plan.fragmented() {
        return Err(hidden());
    }
    files::open(&pool, &live.file).await?;
    load(&pool, id, &key).await?;
    let text = if live.plan.segmented_mp4() {
        key.variant(&live.plan)?;
        if key.rendition.is_some() {
            render::playlist_mp4(&live.boundaries, &key.ticket)
        } else {
            // The master names the codecs, which the first segment records.
            let input = files::input(&pool, &live.file).await?;
            let first = render::chunk(id, 0, None, &input, &live.plan, &live.boundaries)
                .await
                .map_err(|_| conversion_failed(&live))?;
            load(&pool, id, &key).await?;
            render::master_mp4(&live.plan, &live.boundaries, &first, &key.ticket)
                .map_err(|_| conversion_failed(&live))?
        }
    } else if !live.plan.renditions.is_empty() && key.rendition.is_none() {
        render::master(&live.plan.renditions, &key.ticket)
    } else {
        render::playlist(
            &live.boundaries,
            &key.ticket,
            key.variant(&live.plan)?,
            live.plan.action == Action::Transcode,
            render::joins(&live.plan),
        )
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        text,
    )
        .into_response())
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "SegmentPath")]
pub struct Part {
    id: Uuid,
    /// A zero-based segment number followed by .ts, or by .m4s for copied
    /// video in MP4. The name init.mp4 returns the MP4 initialization segment.
    part: String,
}

pub async fn segment(
    State(pool): State<PgPool>,
    Path(Part { id, part }): Path<Part>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = load(&pool, id, &key).await?;
    if live.plan.action == Action::Direct || live.plan.fragmented() {
        return Err(hidden());
    }
    let mp4 = live.plan.segmented_mp4();
    let init = mp4 && part == "init.mp4";
    let n: usize = if init {
        0
    } else {
        part.strip_suffix(if mp4 { ".m4s" } else { ".ts" })
            .and_then(|v| v.parse().ok())
            .ok_or_else(hidden)?
    };
    let variant = key.variant(&live.plan)?;
    if n >= live.boundaries.len().saturating_sub(1) {
        return Err(hidden());
    }
    let input = files::input(&pool, &live.file).await?;
    let job = render::chunk(id, n, variant, &input, &live.plan, &live.boundaries);
    tokio::pin!(job);
    let result = loop {
        tokio::select! {
            r=&mut job=>break r,
            _=tokio::time::sleep(Duration::from_secs(1))=>{load(&pool,id,&key).await?;}
        }
    };
    let chunk = match result {
        Ok(chunk) => chunk,
        Err(_) => return Err(conversion_failed(&live)),
    };
    if let Err(error) = load(&pool, id, &key).await {
        render::clear(id);
        return Err(error);
    }
    if !touch(&pool, id, &account::digest(&key.ticket)).await? {
        live::ended(id, live::Ended::Revoked);
        clear(id);
        return Err(hidden());
    }
    let data = if init { chunk.init } else { chunk.data };
    let bytes = data.len() as i64;
    let kind = if mp4 { "video/mp4" } else { "video/mp2t" };
    live.record(|stats| {
        stats.decoder = Some(chunk.decoder.to_owned());
        stats.encoder = Some(chunk.encoder.to_owned());
        stats.error_code = None;
        stats.pipeline_failover |= chunk.retries > 0;
        stats.delivered_bytes = stats.delivered_bytes.saturating_add(bytes);
        if init {
            return;
        }
        let current = n as i32;
        if current
            != stats
                .last_segment
                .map_or(0, |previous| previous.saturating_add(1))
            && stats.last_segment != Some(current)
        {
            stats.seeks = stats.seeks.saturating_add(1);
        }
        stats.last_segment = Some(current);
        stats.last_segment_kbps =
            Some(bytes.saturating_mul(8) / (live.boundaries[n + 1] - live.boundaries[n]).max(1));
    });
    Ok((
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        data,
    )
        .into_response())
}

pub async fn subtitle(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let (bytes, start) = cues::read(&pool, id, &key, plan::SubtitleDelivery::Webvtt).await?;
    let bytes = progressive::rebase_subtitles(bytes, start)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/vtt; charset=utf-8"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize, JsonSchema)]
pub struct Preview {
    at_ms: u64,
}
pub async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(q): Query<Preview>,
) -> Result<Response> {
    let mut src = source(&pool, &session, id).await?;
    // A still picture for the seek bar is within every limit.
    src.limits = crate::rights::Limits::NONE;
    src.device = Abilities::default();
    let plan = decision(&src, &Profile::default())?;
    if q.at_ms >= plan.duration_ms {
        return Err(bad("invalid_position"));
    }
    let video = plan.video.ok_or_else(hidden)?;
    let index = prepared::Video::new(id, &src.file.stamp, video, plan.duration_ms);
    // Pictures beside the video come first, then those that Heya made.
    let made = match beside(&pool, id, q.at_ms).await {
        Some(bytes) => Some(bytes),
        None => match index.sheets().await {
            Some(sheets) => sheets.picture(&pool, q.at_ms).await.ok(),
            None => None,
        },
    };
    let bytes = match made {
        Some(bytes) => bytes,
        None => {
            let input = files::input(&pool, &src.file).await?;
            render::preview(&input, q.at_ms, video, &plan.workload)
                .await
                .map_err(ApiError::unavailable)?
        }
    };
    files::open(&pool, &src.file).await?;
    sqlx::query(source_access!("SELECT f.id", "AND f.content_stamp=$4"))
        .bind(id)
        .bind(session.id)
        .bind(&session.digest)
        .bind(&src.file.stamp)
        .fetch_one(&pool)
        .await?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response())
}

// A direct player may have the whole file buffered by the time an administrator
// stops it. Check the original login and ticket without reading any media.
pub async fn check(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let subtitle: Option<String> = sqlx::query_scalar(files::active_ticket!(
        "SELECT subtitle.stamp",
        "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.container IS NOT NULL"
    ))
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .fetch_one(&pool)
    .await?;
    recall(&pool, id).await?;
    check_direct_state(id, subtitle.as_deref())?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn close(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    end(&pool, id, Some(&session.digest), None).await
}
pub async fn stop(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    end(&pool, id, None, Some(&actor)).await
}

fn invalid_input() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlaybackCommand {
    Pause {},
    Play {},
    Message {
        /// From 1 to 300 characters after trimming. Newlines are the only
        /// control characters allowed.
        text: String,
    },
}

pub async fn command_player(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    input: std::result::Result<Json<PlaybackCommand>, JsonRejection>,
) -> Result<StatusCode> {
    let Ok(Json(input)) = input else {
        return Err(invalid_input());
    };
    let message = match &input {
        PlaybackCommand::Message { text } => {
            let text = text.trim();
            if !(1..=300).contains(&text.chars().count())
                || text.chars().any(|c| c.is_control() && c != '\n')
            {
                return Err(invalid_input());
            }
            Some(text.to_owned())
        }
        _ => None,
    };
    let mut tx = pool.begin().await?;
    let (account, session, username, title, from): (Uuid, Uuid, String, Option<String>, String) =
        sqlx::query_as(files::active_ticket!(
            "SELECT p.account_id,p.account_session_id,a.username,
                (SELECT e.display_title FROM entity_files link JOIN entities e ON e.id=link.entity_id
                 WHERE link.file_id=f.id AND (p.entity_id IS NULL OR e.id=p.entity_id)
                 ORDER BY link.part_number,e.id LIMIT 1),
                (SELECT username FROM accounts WHERE id=$2)",
            "AND p.id=$1 AND p.container IS NOT NULL"
        ))
        .bind(id)
        .bind(actor.0.user)
        .fetch_optional(&mut *tx)
        .await?
        .filter(|_| live::get(id).is_some())
        .ok_or_else(hidden)?;
    let (action, command) = match input {
        PlaybackCommand::Pause {} => (
            "playback.paused",
            players::Instruction::Control(players::Command::Pause {}),
        ),
        PlaybackCommand::Play {} => (
            "playback.resumed",
            players::Instruction::Control(players::Command::Play {}),
        ),
        PlaybackCommand::Message { .. } => (
            "playback.messaged",
            players::Instruction::Message(players::Message {
                text: message.unwrap_or_default(),
                from,
            }),
        ),
    };
    // The record names the listener and the title, never the text.
    let title = title.unwrap_or_else(|| id.to_string());
    admin::audit(&mut tx, &actor, action, format!("{username}: {title}")).await?;
    if !players::send_to(account, session, command) {
        return Err(ApiError::new(StatusCode::CONFLICT, "player_unreachable"));
    }
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Serialize, JsonSchema)]
pub struct Playback {
    id: Uuid,
    file_id: Uuid,
    title: Option<String>,
    /// The title that plays, when the file belongs to one.
    entity_id: Option<Uuid>,
    entity_kind: Option<String>,
    /// The series, or the artist, of the title.
    parent_title: Option<String>,
    /// The entity with the poster or cover: the series, the album or the title.
    art_id: Option<Uuid>,
    /// Where the player is in the title, or where the account last reported to be.
    position_ms: Option<i64>,
    client_name: Option<String>,
    username: String,
    created_at: crate::Timestamp,
    last_read_at: Option<crate::Timestamp>,
    expires_at: crate::Timestamp,
    plan: Plan,
    last_segment: Option<i32>,
    /// Transport stream bytes multiplied by eight, divided by segment duration in milliseconds.
    last_segment_kbps: Option<i64>,
    seeks: i32,
    delivered_bytes: i64,
    decoder: Option<String>,
    encoder: Option<String>,
    error_code: Option<String>,
    paused: bool,
    /// Null when the player takes no commands or has nothing open.
    player: Option<PlaybackPlayer>,
}

#[derive(Serialize, JsonSchema)]
struct PlaybackPlayer {
    paused: bool,
}

pub async fn list(session: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Playback>>> {
    if !session.rights.permissions.may_see_activity {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "activity_not_allowed"));
    }
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        account_id: Uuid,
        account_session_id: Uuid,
        file_id: Uuid,
        title: Option<String>,
        entity_id: Option<Uuid>,
        entity_kind: Option<String>,
        parent_title: Option<String>,
        art_id: Option<Uuid>,
        position_ms: Option<i64>,
        client_name: Option<String>,
        username: String,
        created_at: crate::Timestamp,
        last_read_at: Option<crate::Timestamp>,
        expires_at: crate::Timestamp,
        paused: bool,
    }
    let running = playing::running(&pool).await?;
    let rows: Vec<Row> = sqlx::query_as(files::active_ticket!(
        "SELECT p.id,p.account_id,p.account_session_id,p.file_id,a.username,s.device_name AS client_name,p.created_at,p.last_read_at,p.expires_at,p.paused,
            item.title,item.entity_id,item.entity_kind,item.parent_title,item.art_id,
            CASE WHEN item.entity_kind='track' THEN
                (SELECT e.last_position_ms FROM play_events e WHERE e.account_id=p.account_id
                   AND e.entity_id=item.entity_id AND e.playback_id=p.id)
            ELSE (SELECT h.position FROM account_items h WHERE h.position_unit IS NOT NULL AND h.account_id=p.account_id
               AND h.entity_id=item.entity_id AND h.position_unit='ms') END AS position_ms",
        "AND p.container IS NOT NULL AND p.id=ANY($3) AND ($1::uuid[] IS NULL OR l.id=ANY($1))
           AND ($2::uuid IS NULL OR age_allows_file($2,f.id))
         ORDER BY p.created_at DESC LIMIT 200",
        "LEFT JOIN LATERAL (SELECT e.display_title AS title,e.id AS entity_id,e.kind AS entity_kind,
                CASE WHEN e.kind IN ('episode','track') THEN coalesce(top.display_title,up.display_title)
                     ELSE up.display_title END AS parent_title,
                CASE WHEN e.kind='episode' THEN coalesce(top.id,up.id,e.id)
                     ELSE coalesce(up.id,e.id) END AS art_id
             FROM entity_files link JOIN entities e ON e.id=link.entity_id
             LEFT JOIN entities up ON up.id=e.parent_id LEFT JOIN entities top ON top.id=up.parent_id
             WHERE link.file_id=f.id AND e.library_id=l.id AND e.available
               AND (p.entity_id IS NULL OR e.id=p.entity_id)
             ORDER BY link.part_number,e.id LIMIT 1) item ON true"
    ))
    // Others see only what plays from libraries that they can open.
    .bind((!session.rights.admin).then_some(&session.rights.libraries))
    .bind(session.rights.age.max_age.map(|_| session.rights.account))
    .bind(running)
    .fetch_all(&pool).await?;
    let entries = rows
        .into_iter()
        .filter_map(|row| {
            let runtime = live::get(row.id)?;
            let stats = runtime.stats();
            let mut plan = runtime.plan.clone();
            if stats.pipeline_failover {
                plan.reasons.push("pipeline_failover".into());
            }
            let shown = |title: Uuid| {
                row.entity_id == Some(title)
                    || runtime
                        .issued
                        .song
                        .is_some_and(|song| song.contains(&title))
            };
            let place = players::place(row.account_id, row.account_session_id)
                .filter(|(title, _)| shown(*title))
                .map(|(_, ms)| ms as i64);
            Some(Playback {
                id: row.id,
                file_id: row.file_id,
                title: row.title,
                entity_id: row.entity_id,
                entity_kind: row.entity_kind,
                parent_title: row.parent_title,
                art_id: row.art_id,
                position_ms: place.or(row.position_ms),
                client_name: row.client_name,
                username: row.username,
                created_at: row.created_at,
                last_read_at: row.last_read_at,
                expires_at: row.expires_at,
                paused: row.paused,
                plan,
                last_segment: stats.last_segment,
                last_segment_kbps: stats.last_segment_kbps,
                seeks: stats.seeks,
                delivered_bytes: stats.delivered_bytes,
                decoder: stats.decoder,
                encoder: stats.encoder,
                error_code: stats.error_code,
                player: players::paused(row.account_id, row.account_session_id)
                    .map(|paused| PlaybackPlayer { paused }),
            })
        })
        .collect();
    Ok(Json(entries))
}

pub async fn subtitle_cues(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let (bytes, _) = cues::read(&pool, id, &key, plan::SubtitleDelivery::Cues).await?;
    let cues = tokio::task::spawn_blocking(move || cues::parse(&bytes))
        .await
        .map_err(ApiError::unavailable)??;
    load(&pool, id, &key).await?;
    Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(cues)).into_response())
}
