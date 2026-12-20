mod audio;
mod cues;
mod intent;
mod loudness;
mod plan;
mod progressive;
mod render;
mod tracks;

use super::{
    ApiError, Problem,
    admin::{Admin, admin},
    client::{Identity, Session, hidden, protected, unauthorized},
    files,
};
use crate::account;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use plan::{Action, Plan, Profile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Acquire, PgPool, types::Json as DbJson};
use std::time::Duration;
use uuid::Uuid;

type Result<T> = std::result::Result<T, ApiError>;
fn bad(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code)
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(audio::routes())
        .merge(intent::routes())
        .merge(tracks::discovery::routes())
        .api_route(
            "/v1/files/{id}/plan",
            post_with(explain, |op| {
                op.id("playbackPlan")
                    .tag("Playback")
                    .security_requirement("session")
                    .summary("Choose direct play, remux, audio conversion or video transcoding")
                    .response::<200, Json<Plan>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/playback",
            post_with(start, |op| {
                op.id("startPlayback")
                    .tag("Playback")
                    .security_requirement("session")
                    .summary("Create a seekable four-hour playback session")
                    .response::<201, Json<Started>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/preview",
            get_with(preview, |op| {
                op.id("previewFrame")
                    .tag("Playback")
                    .security_requirement("session")
                    .summary("Render a JPEG preview at the requested position")
                    .response::<200, axum::body::Bytes>()
            }),
        )
        .api_route(
            "/v1/playback/{id}",
            get_with(check, |op| {
                protected(op)
                    .id("checkPlayback")
                    .tag("Playback")
                    .summary("Check that this login can still play a buffered stream")
                    .response::<204, ()>()
            })
            .delete_with(close, |op| {
                op.id("closePlayback")
                    .tag("Playback")
                    .security_requirement("session")
                    .summary("End playback and invalidate its file URLs")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/stream.mp4",
            get_with(progressive::serve, |op| {
                op.id("playbackMp4")
                    .tag("Playback")
                    .summary("Stream fragmented MP4 from the session's file position")
                    .response::<200, axum::body::Bytes>()
                    .response::<404, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/index.m3u8",
            get_with(playlist, |op| {
                op.id("playbackPlaylist")
                    .tag("Playback")
                    .summary("Read the ticketed HLS playlist")
                    .response::<200, String>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/segments/{part}",
            get_with(segment, |op| {
                op.id("playbackSegment")
                    .tag("Playback")
                    .summary("Read a ticketed MPEG-TS segment by number")
                    .response::<200, axum::body::Bytes>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.json",
            get_with(cues::serve, |op| {
                op.id("playbackCues")
                    .tag("Playback")
                    .summary("Read plain subtitle cues in absolute file time")
                    .response::<200, Json<Vec<cues::Cue>>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.vtt",
            get_with(subtitle, |op| {
                op.id("playbackSubtitles")
                    .tag("Playback")
                    .summary("Read the selected text subtitle stream as WebVTT")
                    .response::<200, String>()
            }),
        )
        .api_route(
            "/v1/admin/playback",
            get_with(list, |op| {
                admin(op, "adminPlayback")
                    .summary("Inspect playback choices, segment activity and acceleration")
                    .response::<200, Json<Vec<Playback>>>()
            }),
        )
        .api_route(
            "/v1/admin/playback/{id}",
            delete_with(stop, |op| {
                admin(op, "adminStopPlayback")
                    .summary("Revoke a playback session and stop in-flight segment work")
                    .response::<204, ()>()
            }),
        )
}

#[derive(sqlx::FromRow)]
struct Source {
    #[sqlx(flatten)]
    file: files::LocalFile,
    probe: Value,
}
async fn source(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Source> {
    let mut s: Source = sqlx::query_as(
        "SELECT l.root_path,l.link_root,f.path,f.stamp,f.probe,
        f.probe#>>'{format,format_name}' AS container FROM library_file f
        JOIN library l ON l.id=f.library_id JOIN library_access a ON a.library_id=l.id
        WHERE f.id=$1 AND a.account_id=$2 AND f.missing_since IS NULL AND NOT f.retired
        AND f.class IN ('primary','extra') AND f.probe IS NOT NULL AND NOT(f.probe ? 'error')",
    )
    .bind(id)
    .bind(user)
    .fetch_one(pool)
    .await?;
    if s.probe["pending"] == true {
        s.probe = inspect_pending(pool, user, id, &s.file).await?;
    }
    Ok(s)
}

// A bounded initial scan leaves most NAS files unprobed. Inspect on the first
// play/plan request, then reuse the result until the scanned identity changes.
async fn inspect_pending(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    file: &files::LocalFile,
) -> Result<Value> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let lock = sqlx::postgres::PgAdvisoryLock::new(format!("heya:probe:{id}"));
    let mut conn = lock.acquire(pool.acquire().await?).await?;
    let previous:Value=sqlx::query_scalar("SELECT f.probe FROM library_file f JOIN library_access a USING(library_id)
        WHERE f.id=$1 AND f.stamp=$2 AND a.account_id=$3 AND f.missing_since IS NULL AND NOT f.retired")
        .bind(id).bind(&file.stamp).bind(user).fetch_one(&mut *conn).await?;
    if previous["pending"] != true {
        return if previous.get("error").is_some() {
            Err(hidden())
        } else {
            Ok(previous)
        };
    }
    let (_, path, length) = files::open(file).await?;
    let mut probe = crate::library::probe::read_path(&path, length)
        .await
        .map_err(ApiError::unavailable)?;
    // A rename or replacement during ffprobe must not publish stale details.
    files::open(file).await?;
    probe["inspector"] = serde_json::json!(2);
    // Inventory and deferred inspection lock the library before updating a
    // file. Follow that order after FFprobe exits, including for chapter changes
    // whose visibility trigger needs the library row.
    let mut tx = (&mut *conn).begin().await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT l.id FROM library l JOIN library_file f ON f.library_id=l.id
         WHERE f.id=$1 FOR UPDATE OF l",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let updated=sqlx::query("UPDATE library_file f SET probe=$1
        WHERE f.id=$2 AND f.stamp=$3 AND f.probe->>'pending'='true' AND NOT f.retired AND f.missing_since IS NULL
        AND EXISTS(SELECT FROM library_access a WHERE a.library_id=f.library_id AND a.account_id=$4)")
        .bind(&probe).bind(id).bind(&file.stamp).bind(user).execute(&mut *tx).await?;
    if updated.rows_affected() != 1 {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    tx.commit().await?;
    if probe.get("error").is_some() {
        return Err(hidden());
    }
    Ok(probe)
}

fn decision(source: &Source, p: &Profile) -> Result<Plan> {
    let extension = source.file.path.rsplit('.').next().unwrap_or("");
    let mut plan = plan::decide(&source.probe, p, extension).map_err(bad)?;
    plan.offer_qualities(&source.probe, p, extension);
    Ok(plan)
}
async fn explain(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(profile): Json<Profile>,
) -> Result<Json<Plan>> {
    Ok(Json(decision(
        &source(&pool, session.user, id).await?,
        &profile,
    )?))
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlaybackSession")]
struct Started {
    markers: Vec<crate::library::markers::Marker>,
    id: Uuid,
    plan: Plan,
    url: String,
    subtitle_url: Option<String>,
    expires_in_seconds: u32,
}

async fn start(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(profile): Json<Profile>,
) -> Result<(StatusCode, Json<Started>)> {
    let src = source(&pool, session.user, id).await?;
    let prepared = prepare(&pool, id, src, &profile).await?;
    let started = prepared
        .issue(&pool, &session, PlayScope::File, None)
        .await?;
    Ok((StatusCode::CREATED, Json(started)))
}

struct Prepared {
    file_id: Uuid,
    stamp: String,
    plan: Plan,
    markers: Vec<crate::library::markers::Marker>,
    boundaries: Vec<i64>,
}

enum PlayScope<'a> {
    File,
    Video(&'a intent::StateData),
    Quality(&'a intent::StateData, Uuid, &'a Value),
    Audio(Uuid),
}

// Check once on first use. A server with no FFmpeg can still serve originals.
async fn require_ffmpeg() -> Result<()> {
    static READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    READY
        .get_or_try_init(|| async {
            let mut command = tokio::process::Command::new("ffmpeg");
            command.arg("-version");
            crate::library::probe::output(command, 128 << 10)
                .await
                .ok()
                .flatten()
                .filter(|data| !data.is_empty())
                .map(|_| ())
                .ok_or_else(|| {
                    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "transcoder_unavailable")
                })
        })
        .await
        .copied()
}

async fn prepare(pool: &PgPool, id: Uuid, src: Source, profile: &Profile) -> Result<Prepared> {
    prepare_video(pool, id, src, profile, None).await
}

async fn prepare_video(
    pool: &PgPool,
    id: Uuid,
    src: Source,
    profile: &Profile,
    warm: Option<&intent::Warm>,
) -> Result<Prepared> {
    let mut plan = decision(&src, profile)?;
    let markers = if plan.video.is_some() {
        crate::library::markers::for_file(pool, id, &src.probe).await?
    } else {
        vec![]
    };
    let (_handle, path, _) = files::open(&src.file).await?;
    if plan.action != Action::Direct || tracks::needs_vtt(&plan) {
        require_ffmpeg().await?;
    }
    let boundaries = if let Some(warm) = warm.filter(|w| w.reuse(id, &src.file.stamp, &mut plan, profile)) {
        warm.boundaries.clone()
    } else {
        render::boundaries(&path, &mut plan, profile).await.map_err(bad)?
    };
    Ok(Prepared {
        file_id: id,
        stamp: src.file.stamp,
        plan,
        markers,
        boundaries,
    })
}

impl Prepared {
    async fn issue(
        self,
        pool: &PgPool,
        session: &Session,
        scope: PlayScope<'_>,
        replacing: Option<(Uuid, Value)>,
    ) -> Result<Started> {
        let Prepared {
            file_id: id,
            stamp,
            plan,
            markers,
            boundaries,
        } = self;
        let stage = match &scope {
            PlayScope::Quality(_, old, snapshot) => Some((*old, *snapshot)),
            _ => None,
        };
        let (stored, item) = match scope {
            PlayScope::File => (intent::stored_plan(&plan, None)?, None),
            PlayScope::Video(state) | PlayScope::Quality(state, ..) => (
                intent::stored_plan(&plan, Some(state))?,
                Some(state.item_id),
            ),
            PlayScope::Audio(item) => {
                let mut stored = intent::stored_plan(&plan, None)?;
                stored["_audio"] = serde_json::json!({"item_id":item});
                (stored, Some(item))
            }
        };
        let token = account::token();
        let playback = Uuid::new_v4();
        let mut tx = pool.begin().await?;
        if let Some((old, expected)) = stage {
            // Lock in the same order as progress and replacement. Normal progress
            // updates can continue while the quality candidate is being prepared.
            sqlx::query("SELECT t.digest FROM file_ticket t JOIN playback p ON p.ticket=t.digest
                 WHERE p.id=$1 AND t.file_id=$2 AND t.stamp=$3 AND t.session_digest=$4
                   AND t.expires_at>clock_timestamp() FOR UPDATE OF t")
                .bind(old).bind(id).bind(&stamp).bind(&session.digest)
                .fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "playback_changed"))?;
            sqlx::query("SELECT id FROM playback WHERE id=$1
                 AND (plan->'_intent')-'last_observed_at'=($2::jsonb-'last_observed_at') FOR UPDATE")
                .bind(old).bind(expected).fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "playback_changed"))?;
        }
        if let Some((old, expected)) = &replacing {
            // Progress writes lock the ticket before the playback. Use the same
            // order and reject a seek or track change during preparation.
            sqlx::query("SELECT t.digest FROM file_ticket t JOIN playback p ON p.ticket=t.digest
                WHERE p.id=$1 AND t.session_digest=$2 FOR UPDATE OF t")
                .bind(old).bind(&session.digest).fetch_one(&mut *tx).await?;
            sqlx::query("SELECT id FROM playback WHERE id=$1 AND plan->'_intent'=$2 FOR UPDATE")
                .bind(old).bind(expected).fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "playback_changed"))?;
            // Consume a transition once. A failed replacement rolls this back.
            sqlx::query(
                "DELETE FROM file_ticket t USING playback p,library_file f,library_access a
            WHERE t.digest=p.ticket AND t.session_digest=$1 AND p.id=$2 AND t.expires_at>clock_timestamp()
              AND f.id=t.file_id AND f.stamp=t.stamp AND NOT f.retired AND f.missing_since IS NULL
              AND EXISTS(SELECT FROM media_source ms JOIN media_item i ON i.id=ms.item_id
                  WHERE ms.file_id=f.id AND i.library_id=f.library_id AND i.available
                    AND i.id=(p.plan#>>'{_intent,item_id}')::uuid)
              AND a.library_id=f.library_id AND a.account_id=$3 RETURNING p.id",
            )
            .bind(&session.digest)
            .bind(old)
            .bind(session.user)
            .fetch_one(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO file_ticket(digest,session_digest,file_id,stamp)
        SELECT $1,s.digest,f.id,f.stamp FROM login_session s JOIN library_access a ON s.account_id=a.account_id
        JOIN library_file f ON a.library_id=f.library_id
        WHERE s.digest=$2 AND s.account_id=$6 AND s.expires_at>clock_timestamp()
        AND EXISTS(SELECT FROM account u WHERE u.id=s.account_id AND u.enabled)
        AND f.id=$3 AND f.stamp=$4 AND f.missing_since IS NULL AND NOT f.retired
        AND ($5::uuid IS NULL OR EXISTS (SELECT FROM media_source ms JOIN media_item i ON i.id=ms.item_id
            AND i.library_id=f.library_id WHERE ms.file_id=f.id AND i.available AND i.id=$5))
        RETURNING file_id")
        .bind(account::digest(&token)).bind(&session.digest).bind(id).bind(stamp)
        .bind(item).bind(session.user).fetch_one(&mut *tx).await?;
        sqlx::query("INSERT INTO playback(id,ticket,plan,boundaries) VALUES($1,$2,$3,$4)")
            .bind(playback)
            .bind(account::digest(&token))
            .bind(DbJson(&stored))
            .bind(boundaries)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if let Some((old, _)) = replacing {
            intent::discard(old);
            render::clear(old);
        }
        let url = if plan.action == Action::Direct {
            format!("/v1/files/{id}/content?ticket={token}")
        } else if plan.fragmented() {
            format!("/v1/playback/{playback}/stream.mp4?ticket={token}")
        } else {
            format!("/v1/playback/{playback}/index.m3u8?ticket={token}")
        };
        let subtitle_url = tracks::needs_vtt(&plan).then(|| {
            let extension = match plan.subtitle_delivery {
                plan::SubtitleDelivery::Cues => "json",
                plan::SubtitleDelivery::Webvtt => "vtt",
            };
            format!("/v1/playback/{playback}/subtitles.{extension}?ticket={token}")
        });
        Ok(Started {
            markers,
            id: playback,
            plan,
            url,
            subtitle_url,
            expires_in_seconds: 14400,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlaybackTicket")]
struct Key {
    ticket: String,
    rendition: Option<usize>,
}
impl Key {
    fn variant(&self, plan: &Plan) -> Result<Option<usize>> {
        match self.rendition {
            Some(n) if n < plan.renditions.len() => Ok(Some(n)),
            None if plan.renditions.is_empty() => Ok(None),
            _ => Err(hidden()),
        }
    }
}
#[derive(sqlx::FromRow)]
struct Live {
    account_id: Uuid,
    file_id: Uuid,
    #[sqlx(flatten)]
    file: files::LocalFile,
    plan: DbJson<Plan>,
    boundaries: Vec<i64>,
}
async fn load(pool: &PgPool, id: Uuid, key: &Key) -> Result<Live> {
    if key.ticket.len() != 64 || !key.ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unauthorized());
    }
    let live:Live=sqlx::query_as("SELECT s.account_id,t.file_id,p.plan,p.boundaries,l.root_path,l.link_root,f.path,f.stamp,
        f.probe#>>'{format,format_name}' AS container FROM playback p JOIN file_ticket t ON t.digest=p.ticket
        JOIN login_session s ON s.digest=t.session_digest JOIN account u ON s.account_id=u.id
        JOIN library_file f ON t.file_id=f.id JOIN library l ON l.id=f.library_id
        JOIN library_access a ON a.library_id=l.id AND a.account_id=u.id
        WHERE p.id=$1 AND t.digest=$2 AND t.stamp=f.stamp AND f.missing_since IS NULL AND NOT f.retired
        AND s.expires_at>now() AND t.expires_at>now() AND u.enabled")
        .bind(id).bind(account::digest(&key.ticket)).fetch_one(pool).await?;
    Ok(live)
}

async fn playlist(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = load(&pool, id, &key).await?;
    if live.plan.action == Action::Direct || live.plan.fragmented() {
        return Err(hidden());
    }
    let text = if !live.plan.renditions.is_empty() && key.rendition.is_none() {
        render::master(&live.plan.renditions, &key.ticket)
    } else {
        render::playlist(
            &live.boundaries,
            &key.ticket,
            key.variant(&live.plan)?,
            live.plan.action == Action::Transcode,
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
struct Part {
    id: Uuid,
    part: String,
}

async fn segment(
    State(pool): State<PgPool>,
    Path(Part { id, part }): Path<Part>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let n: usize = part
        .strip_suffix(".ts")
        .and_then(|v| v.parse().ok())
        .ok_or_else(hidden)?;
    let live = load(&pool, id, &key).await?;
    if live.plan.action == Action::Direct || live.plan.fragmented() {
        return Err(hidden());
    }
    let variant = key.variant(&live.plan)?;
    if n >= live.boundaries.len().saturating_sub(1) {
        return Err(hidden());
    }
    let (_file, path, _) = files::open(&live.file).await?;
    let job = render::chunk(id, n, variant, &path, &live.plan, &live.boundaries);
    tokio::pin!(job);
    let result = loop {
        tokio::select! {
            r=&mut job=>break r,
            _=tokio::time::sleep(Duration::from_secs(1))=>{load(&pool,id,&key).await?;}
        }
    };
    let chunk = match result {
        Ok(chunk) => chunk,
        Err(_) => {
            sqlx::query("UPDATE playback SET error_code='conversion_failed' WHERE id=$1")
                .bind(id)
                .execute(&pool)
                .await?;
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "conversion_failed",
            ));
        }
    };
    if let Err(error) = load(&pool, id, &key).await {
        render::clear(id);
        return Err(error);
    }
    sqlx::query("UPDATE playback SET last_read_at=now(), decoder=$2,encoder=$3,error_code=NULL,
        plan=CASE WHEN $6 AND NOT(plan->'reasons' ? 'pipeline_failover')
          THEN jsonb_set(plan,'{reasons}',(plan->'reasons') || '[\"pipeline_failover\"]'::jsonb) ELSE plan END,
        delivered_bytes=delivered_bytes+$4,seeks=seeks+CASE WHEN $5<>coalesce(last_segment+1,0) AND $5 IS DISTINCT FROM last_segment THEN 1 ELSE 0 END,
        last_segment=$5,last_segment_kbps=($4*8)/greatest(boundaries[$5+2]-boundaries[$5+1],1) WHERE id=$1 RETURNING id").bind(id).bind(chunk.decoder).bind(chunk.encoder)
        .bind(chunk.data.len() as i64).bind(n as i32).bind(chunk.retries > 0).fetch_one(&pool).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "video/mp2t"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        chunk.data,
    )
        .into_response())
}

async fn subtitle(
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
struct Preview {
    at_ms: u64,
}
async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(q): Query<Preview>,
) -> Result<Response> {
    let src = source(&pool, session.user, id).await?;
    let plan = decision(&src, &Profile::default())?;
    if q.at_ms >= plan.duration_ms {
        return Err(bad("invalid_position"));
    }
    let video = plan.video.ok_or_else(hidden)?;
    let (_file, path, _) = files::open(&src.file).await?;
    let bytes = render::preview(&path, q.at_ms, video, &plan.workload)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response())
}

async fn end(
    pool: &PgPool,
    id: Uuid,
    session: Option<&[u8]>,
    admin: Option<&Admin>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    if let Some(actor) = admin {
        super::admin::audit(&mut tx, actor, "playback.stopped", id).await?;
    }
    sqlx::query(
        "DELETE FROM file_ticket t USING playback p WHERE t.digest=p.ticket AND p.id=$1
        AND ($2::bytea IS NULL OR t.session_digest=$2) RETURNING t.file_id",
    )
    .bind(id)
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    intent::discard(id);
    render::clear(id);
    Ok(StatusCode::NO_CONTENT)
}

// A direct player may have the whole file buffered by the time an administrator
// stops it. Check the original login and ticket without reading any media.
async fn check(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    sqlx::query(
        "SELECT 1 FROM playback p JOIN file_ticket t ON p.ticket=t.digest
         JOIN library_file f ON f.id=t.file_id AND f.stamp=t.stamp
         JOIN library_access a ON a.library_id=f.library_id
         WHERE p.id=$1 AND t.session_digest=$2 AND a.account_id=$3 AND t.expires_at>now()
           AND f.missing_since IS NULL AND NOT f.retired",
    )
    .bind(id)
    .bind(session.digest)
    .bind(session.user)
    .fetch_one(&pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn close(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    end(&pool, id, Some(&session.digest), None).await
}
async fn stop(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    end(&pool, id, None, Some(&actor)).await
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Playback {
    id: Uuid,
    file_id: Uuid,
    title: Option<String>,
    client_name: Option<String>,
    username: String,
    created_at: crate::Timestamp,
    last_read_at: Option<crate::Timestamp>,
    expires_at: crate::Timestamp,
    #[schemars(with = "Plan")]
    plan: DbJson<Plan>,
    last_segment: Option<i32>,
    /// Transport stream bytes multiplied by eight, divided by segment duration in milliseconds.
    last_segment_kbps: Option<i64>,
    seeks: i32,
    delivered_bytes: i64,
    decoder: Option<String>,
    encoder: Option<String>,
    error_code: Option<String>,
}
async fn list(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<Playback>>> {
    Ok(Json(sqlx::query_as("SELECT p.id,t.file_id,u.username,s.client_name,
        (SELECT i.title FROM media_source ms JOIN media_item i ON i.id=ms.item_id
            WHERE ms.file_id=t.file_id AND i.available ORDER BY ms.position,i.number,i.id LIMIT 1) AS title,p.created_at,p.last_read_at,t.expires_at,
        p.plan,p.last_segment,p.last_segment_kbps,p.seeks,p.delivered_bytes,p.decoder,p.encoder,p.error_code
        FROM playback p JOIN file_ticket t ON p.ticket=t.digest JOIN login_session s ON s.digest=t.session_digest
        JOIN account u ON u.id=s.account_id WHERE t.expires_at>now() AND s.expires_at>now()
        ORDER BY p.created_at DESC LIMIT 200").fetch_all(&pool).await?))
}
