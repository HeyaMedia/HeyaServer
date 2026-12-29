mod audio;
pub(in crate::http) use audio::{WholeSong, whole_song};
mod cues;
mod device;
mod encoded;
mod intent;
mod languages;
mod live;
mod loudness;
mod mp4;
pub(crate) mod on_screen;
mod plan;
pub(crate) mod prepared;
mod still;
pub(in crate::http) mod watch;
pub(in crate::http) use still::{StillError, still};
mod progressive;
mod render;
mod saved;
pub(in crate::http) use saved::recall;
mod playing;
mod steps;
pub(crate) use saved::recall_all;
mod tracks;
pub(in crate::http) use tracks::opensubtitles;

use super::{
    ApiError, Problem,
    admin::{Admin, admin},
    client::{Identity, Session, hidden, protected, unauthorized},
    files,
    openapi::{TICKET_SECURITY, media_types, text_media_type},
    players,
};
use crate::{account, library::trickplay::Sheets};
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with},
};
use aide::transform::TransformOperation;
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
pub(in crate::http) use device::Abilities;
pub(in crate::http) use plan::AppPlayer;
use plan::{Action, Plan, Profile};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

type Result<T> = std::result::Result<T, ApiError>;

pub(crate) use tracks::styled::name as styled_name;

/// Remove downloaded subtitle files that the database no longer names.
pub(crate) async fn sweep_subtitles(pool: &PgPool) -> anyhow::Result<u64> {
    tracks::downloads::sweep(pool).await
}
fn preference<'a>(key: &str, value: &'a str) -> Option<&'a str> {
    use crate::keys::{Key, Scope};
    Key::lookup(Scope::Account, key)
        .ok()?
        .parse(value)
        .ok()?
        .public_text()
}

fn bad(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code)
}

/// Why a file cannot be planned. A limit of the account is a missing right.
fn refused(code: &'static str) -> ApiError {
    if matches!(code, "quality_not_allowed" | "conversion_not_allowed") {
        ApiError::new(StatusCode::FORBIDDEN, code)
    } else {
        bad(code)
    }
}

fn ticketed(op: TransformOperation<'_>) -> TransformOperation<'_> {
    op.security_requirement(TICKET_SECURITY)
        .response::<401, Json<Problem>>()
        .response::<404, Json<Problem>>()
        .response::<503, Json<Problem>>()
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(audio::routes())
        .merge(intent::routes())
        .merge(languages::routes())
        .merge(tracks::discovery::routes())
        .merge(tracks::downloads::routes())
        .merge(tracks::item::routes())
        .merge(on_screen::routes())
        .merge(tracks::styled::routes())
        // Outside the OpenAPI document: only the native player reads it.
        .route(
            "/v1/playback/{id}/audio.m4a",
            axum::routing::get(encoded::serve),
        )
        // A download, for a client that keeps songs on its disk.
        .route(
            "/v1/files/{id}/audio.m4a",
            axum::routing::get(encoded::download),
        )
        .api_route(
            "/v1/files/{id}/plan",
            post_with(explain, |op| {
                protected(op)
                    .id("playbackPlan")
                    .tag("Playback")
                    .summary("Choose direct play, remux, audio conversion or video transcoding")
                    .response::<200, Json<Plan>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/playback",
            post_with(start, |op| {
                protected(op)
                    .id("startPlayback")
                    .tag("Playback")
                    .summary("Create a seekable four-hour playback session")
                    .response::<201, Json<Started>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/files/{id}/preview",
            get_with(preview, |op| {
                protected(op)
                    .id("previewFrame")
                    .tag("Playback")
                    .summary("Render a JPEG preview at the requested position")
                    .response_with::<200, Bytes, _>(|r| media_types(r, &["image/jpeg"]))
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
                    .response::<429, Json<Problem>>()
                    .response::<503, Json<Problem>>()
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
                    .response::<503, Json<Problem>>()
            })
            .delete_with(close, |op| {
                protected(op)
                    .id("closePlayback")
                    .tag("Playback")
                    .summary("End playback and invalidate its file URLs")
                    .response::<204, ()>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/stream.mp4",
            get_with(progressive::serve, |op| {
                ticketed(op)
                    .id("playbackMp4")
                    .tag("Playback")
                    .summary("Stream fragmented MP4 from the session's file position")
                    .response_with::<200, Bytes, _>(|r| media_types(r, &["video/mp4"]))
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/index.m3u8",
            get_with(playlist, |op| {
                ticketed(op)
                    .id("playbackPlaylist")
                    .tag("Playback")
                    .summary("Read the ticketed HLS playlist")
                    .response_with::<200, String, _>(|r| {
                        text_media_type(r, "application/vnd.apple.mpegurl")
                    })
            }),
        )
        .api_route(
            "/v1/playback/{id}/segments/{part}",
            get_with(segment, |op| {
                ticketed(op)
                    .id("playbackSegment")
                    .tag("Playback")
                    .summary("Read a ticketed MPEG-TS or MP4 segment")
                    .response_with::<200, Bytes, _>(|r| {
                        media_types(r, &["video/mp2t", "video/mp4"])
                    })
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.json",
            get_with(cues::serve, |op| {
                ticketed(op)
                    .id("playbackCues")
                    .tag("Playback")
                    .summary("Read plain subtitle cues in absolute file time")
                    .response::<200, Json<Vec<cues::Cue>>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/subtitles.vtt",
            get_with(subtitle, |op| {
                ticketed(op)
                    .id("playbackSubtitles")
                    .tag("Playback")
                    .summary("Read the selected text subtitle stream as WebVTT")
                    .response_with::<200, String, _>(|r| text_media_type(r, "text/vtt"))
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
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
        .api_route(
            "/v1/admin/playback/{id}/commands",
            post_with(command_player, |op| {
                admin(op, "adminCommandPlayback")
                    .summary("Pause, resume or message the player of a playback session")
                    .input::<Json<PlaybackCommand>>()
                    .response::<202, ()>()
            }),
        )
}

struct Source {
    file: files::LocalFile,
    probe: Value,
    /// What the account that asks may receive.
    limits: crate::rights::Limits,
    device: Abilities,
}

macro_rules! source_access {
    // The same rights for a list of files in `$1`.
    (many $select:literal, $joins:literal) => {
        source_access!(@"f.id=ANY($1)", $select, "", $joins)
    };
    ($select:literal, $filter:literal $(, $joins:literal)?) => {
        source_access!(@"f.id=$1", $select, $filter $(, $joins)?)
    };
    (@$which:literal, $select:literal, $filter:literal $(, $joins:literal)?) => {
        concat!(
            $select,
            " FROM library_files f JOIN library_paths root ON root.id=f.library_path_id
            JOIN libraries l ON l.id=root.library_id
            JOIN library_access g ON g.library_id=l.id
            JOIN account_sessions s ON s.account_id=g.account_id JOIN accounts a ON a.id=s.account_id ",
            $($joins,)?
            " WHERE ",
            $which,
            " AND s.id=$2 AND s.token_hash=$3 AND s.revoked_at IS NULL
              AND s.expires_at>clock_timestamp() AND NOT a.disabled AND l.removed_at IS NULL
              AND f.status='ok' AND f.class IN ('primary','extra')
              AND (a.max_age IS NULL OR age_allows_file(a.id,f.id)) ",
            $filter,
        )
    };
}
use source_access;

async fn stored_probe(conn: &mut sqlx::PgConnection, id: Uuid) -> Result<Value> {
    crate::library::inventory::facts::load(conn, &[id])
        .await
        .map_err(ApiError::unavailable)?
        .remove(&id)
        .map(|facts| facts.probe)
        .ok_or_else(hidden)
}

async fn source(pool: &PgPool, session: &Session, id: Uuid) -> Result<Source> {
    let file: files::LocalFile = sqlx::query_as(source_access!(
        "SELECT f.library_path_id,f.path,f.content_stamp AS stamp,f.container",
        ""
    ))
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .fetch_one(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    let mut probe = stored_probe(&mut conn, id).await?;
    drop(conn);
    if probe["pending"] == true {
        probe = inspect_pending(pool, session, id, &file).await?;
    }
    Ok(Source {
        file,
        probe,
        limits: session.rights.limits,
        device: Abilities::of(pool, session.id).await?,
    })
}

// Inspect on the first play request and publish typed facts under the scanner's lock order.
async fn inspect_pending(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    file: &files::LocalFile,
) -> Result<Value> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _slot = SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let lock = sqlx::postgres::PgAdvisoryLock::new(format!("heya:probe:{id}"));
    let mut conn = lock.acquire(pool.acquire().await?).await?;
    let pending: bool = sqlx::query_scalar(source_access!(
        "SELECT f.probed_at IS NULL",
        "AND f.content_stamp=$4"
    ))
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .bind(&file.stamp)
    .fetch_one(&mut *conn)
    .await?;
    if !pending {
        return stored_probe(&mut conn, id).await;
    }
    let opened = files::open(pool, file).await?;
    let probe = crate::library::probe::read(&opened)
        .await
        .map_err(ApiError::unavailable)?;
    files::open(pool, file).await?;
    // The file can be read again, so nobody waits for the disk.
    let mut tx = crate::db::begin_found(&mut conn).await?;
    // Beside a scan too. The lock of the file below orders the two.
    sqlx::query(source_access!(
        "SELECT l.id",
        "AND f.content_stamp=$4 FOR KEY SHARE OF l"
    ))
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .bind(&file.stamp)
    .fetch_one(&mut *tx)
    .await?;
    let (kind, pending): (crate::library::Kind, bool) = sqlx::query_as(source_access!(
        "SELECT l.kind,f.probed_at IS NULL",
        "AND f.content_stamp=$4 FOR UPDATE OF f"
    ))
    .bind(id)
    .bind(session.id)
    .bind(&session.digest)
    .bind(&file.stamp)
    .fetch_one(&mut *tx)
    .await?;
    if pending {
        crate::library::inventory::facts::save_probe(&mut tx, id, kind, &probe)
            .await
            .map_err(ApiError::unavailable)?;
    }
    tx.commit().await?;
    if pending && (probe.get("error").is_some() || probe["encrypted"] == true) {
        return Err(hidden());
    }
    stored_probe(&mut conn, id).await
}

fn decision(source: &Source, p: &Profile) -> Result<Plan> {
    let mut own = p.clone();
    own.device = source.device;
    let p = &own;
    let extension = source.file.path.rsplit('.').next().unwrap_or("");
    let mut plan = plan::decide(&source.probe, p, extension, &source.limits).map_err(refused)?;
    plan.offer_qualities(&source.probe, p, extension, &source.limits);
    Ok(plan)
}
async fn explain(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(profile): Json<Profile>,
) -> Result<Json<Plan>> {
    Ok(Json(decision(
        &source(&pool, &session, id).await?,
        &profile,
    )?))
}

/// How an app of a compatible API gets a file.
pub(in crate::http) enum AppWay {
    Original,
    /// A stream that Heya makes, with segments of MP4 or of MPEG-TS.
    Stream {
        mp4: bool,
    },
}

fn app_profile(source: &Source, player: &AppPlayer) -> Profile {
    let extension = source.file.path.rsplit('.').next().unwrap_or("");
    Profile::of_app(player, &source.probe, extension, &source.limits)
}

/// The tracks that playback would take of a file, for an app that asks before
/// it plays: the audio's and the subtitle's numbers in the file, or the row of
/// a subtitle that is a file of its own.
pub(in crate::http) struct Preselected {
    pub(in crate::http) audio: Option<u32>,
    pub(in crate::http) subtitle: Option<u32>,
    pub(in crate::http) stored_subtitle: Option<Uuid>,
}

/// The version of a title that playback would take when nobody names one.
pub(in crate::http) async fn preselect_version(
    pool: &PgPool,
    account: Uuid,
    title: Uuid,
    limits: &crate::rights::Limits,
) -> Result<Uuid> {
    intent::version(pool, account, title, limits).await
}

pub(in crate::http) async fn preselect(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    probe: &Value,
) -> Result<Preselected> {
    let mut profile = Profile::default();
    tracks::choose(pool, account, file, probe, &mut profile, None, None).await?;
    Ok(Preselected {
        audio: profile.audio_stream,
        subtitle: profile.subtitle_stream,
        stored_subtitle: profile.external_subtitle.map(|subtitle| subtitle.file_id),
    })
}

/// Choose the way, within the limits of the account. Opens and starts nothing.
pub(in crate::http) async fn plan_for_app(
    pool: &PgPool,
    session: &Session,
    file: Uuid,
    player: &AppPlayer,
) -> Result<AppWay> {
    let mut source = source(pool, session, file).await?;
    source.device = player.device;
    let plan = decision(&source, &app_profile(&source, player))?;
    Ok(match plan.action {
        Action::Direct => AppWay::Original,
        _ => AppWay::Stream {
            mp4: plan.segmented_mp4(),
        },
    })
}

/// The ticket of a stream for an app. The server can say it again at any time, so
/// it is not kept.
fn app_ticket(playback: Uuid) -> Result<String> {
    crate::smb::secret::mac("heya.jellyfin.ticket.1", playback.as_bytes())
        .map(hex::encode)
        .map_err(ApiError::unavailable)
}

/// Where the player of the app finds its stream.
pub(in crate::http) fn app_address(playback: Uuid) -> Result<String> {
    let ticket = app_ticket(playback)?;
    Ok(format!(
        "/v1/playback/{playback}/index.m3u8?ticket={ticket}"
    ))
}

/// Plan the stream and give it a ticket. The first segment starts the work.
pub(in crate::http) async fn play_for_app(
    pool: &PgPool,
    session: &Session,
    title: Uuid,
    file: Uuid,
    player: &AppPlayer,
) -> Result<Uuid> {
    let source = source(pool, session, file).await?;
    let player = AppPlayer {
        device: source.device,
        ..player.clone()
    };
    let mut profile = app_profile(&source, &player);
    // An app that names no audio gets what Heya's own players would take.
    if profile.audio_stream.is_none() {
        let chosen = preselect(pool, session.user, file, &source.probe).await?;
        profile.audio_stream = chosen.audio;
    }
    let mut prepared = prepare(pool, file, source, &profile).await?;
    if prepared.plan.action == Action::Direct {
        return Err(bad("no_compatible_output"));
    }
    prepared.app = true;
    // Every stream for an app has another container and no copied picture when
    // the picture is the reason. Only what caused it helps a person.
    let reasons = &mut prepared.plan.reasons;
    let mechanics = |reason: &String| matches!(reason.as_str(), "container" | "decoder_failed");
    if !reasons.iter().all(mechanics) {
        reasons.retain(|reason| !mechanics(reason));
    }
    let started = prepared
        .issue(pool, session, PlayScope::App(title), None)
        .await?;
    Ok(started.id)
}

/// Whether a stream is there still, from memory alone.
pub(in crate::http) fn lives(playback: Uuid) -> bool {
    live::get(playback).is_some()
}

/// Whether this sign-in can go on with a stream of this file.
pub(in crate::http) async fn plays_for_app(
    pool: &PgPool,
    session: &Session,
    playback: Uuid,
    file: Uuid,
) -> Result<bool> {
    recall(pool, playback).await?;
    if !lives(playback) {
        return Ok(false);
    }
    let found: Option<Uuid> = sqlx::query_scalar(files::active_ticket!(
        "SELECT p.id",
        "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND f.id=$4 AND p.container IS NOT NULL"
    ))
    .bind(playback)
    .bind(session.id)
    .bind(&session.digest)
    .bind(file)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// End a stream of this sign-in. One that has ended already is no mistake.
pub(in crate::http) async fn end_for_app(
    pool: &PgPool,
    session: &Session,
    playback: Uuid,
) -> Result<()> {
    match end(pool, playback, Some(&session.digest), None).await {
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            clear(playback);
            Ok(())
        }
        ended => ended.map(|_| ()),
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PlaybackSession")]
struct Started {
    markers: Vec<crate::library::markers::Marker>,
    id: Uuid,
    plan: Plan,
    url: String,
    subtitle_url: Option<String>,
    /// The selected subtitle as ASS in file time, when its styles can be drawn.
    styled_subtitle_url: Option<String>,
    /// The fonts attached to the file, listed with a URL each.
    subtitle_fonts_url: Option<String>,
    expires_in_seconds: u32,
}

async fn start(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(profile): Json<Profile>,
) -> Result<(StatusCode, Json<Started>)> {
    let src = source(&pool, &session, id).await?;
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
    /// The ticket opens the smaller copy and no other route.
    copy_only: bool,
    /// For an app of a compatible API, whose ticket is not kept anywhere.
    app: bool,
}

type Observation = Option<crate::Timestamp>;

struct Snapshot {
    observed: Observation,
    runtime: std::sync::Arc<live::Runtime>,
}

impl Snapshot {
    fn current(&self, id: Uuid) -> Result<()> {
        if live::get(id).is_some_and(|entry| std::sync::Arc::ptr_eq(&entry, &self.runtime)) {
            Ok(())
        } else {
            Err(playback_changed())
        }
    }
}

enum PlayScope<'a> {
    File,
    /// A title that an app of a compatible API plays.
    App(Uuid),
    Video(&'a intent::StateData),
    Quality(&'a intent::StateData, Uuid, &'a Snapshot),
    Audio {
        item: Uuid,
        start: Option<i64>,
        duration: Option<i64>,
        next: Option<Uuid>,
        /// The song asked for. None for a chapter.
        song: Option<Uuid>,
        /// It is loaded while another song plays.
        ahead: bool,
    },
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
    let shown = plan.video.is_some();
    // Online skip marks can take a while. The file is made ready meanwhile.
    let markers = async {
        if !shown {
            return Ok(vec![]);
        }
        crate::library::markers::online::refresh(pool, id).await;
        Result::Ok(crate::library::markers::for_file(pool, id, &src.probe).await?)
    };
    let boundaries = async {
        let input = files::input(pool, &src.file).await?;
        if plan.action != Action::Direct || tracks::needs_vtt(&plan) {
            require_ffmpeg().await?;
        }
        let boundaries =
            if let Some(warm) = warm.filter(|w| w.reuse(id, &src.file.stamp, &mut plan, profile)) {
                warm.boundaries.clone()
            } else {
                render::boundaries(&input, &mut plan, profile, id, &src.file.stamp)
                    .await
                    .map_err(bad)?
            };
        files::open(pool, &src.file).await?;
        Result::Ok(boundaries)
    };
    let (markers, boundaries) = tokio::try_join!(markers, boundaries)?;
    Ok(Prepared {
        copy_only: false,
        app: false,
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
        replacing: Option<(Uuid, Snapshot)>,
    ) -> Result<Started> {
        let Prepared {
            file_id: id,
            stamp,
            plan,
            markers,
            boundaries,
            copy_only,
            app,
        } = self;
        let (song, ahead) = match scope {
            PlayScope::Audio {
                item, song, ahead, ..
            } => (song.map(|song| [song, item]), ahead && song.is_some()),
            _ => (None, false),
        };
        let (video, item, stage, (part_start, part_duration, next)) = match scope {
            PlayScope::File => (None, None, None, (None, None, None)),
            PlayScope::App(item) => (None, Some(item), None, (None, None, None)),
            PlayScope::Video(state) => (Some(state), Some(state.item_id), None, state.issued()),
            PlayScope::Quality(state, old, snapshot) => (
                Some(state),
                Some(state.item_id),
                Some((old, snapshot)),
                state.issued(),
            ),
            PlayScope::Audio {
                item,
                start,
                duration,
                next,
                ..
            } => (None, Some(item), None, (start, duration, next)),
        };
        let slot = live::reserve()?;
        let playback = Uuid::now_v7();
        let token = if app {
            app_ticket(playback)?
        } else {
            account::token()
        };
        let previous = stage.or_else(|| replacing.as_ref().map(|(old, snapshot)| (*old, snapshot)));
        let _mutation = if let Some((old, snapshot)) = previous {
            let guard = snapshot.runtime.mutation.clone().lock_owned().await;
            snapshot.current(old)?;
            Some(guard)
        } else {
            None
        };
        // A crash of PostgreSQL ends the playback anyway.
        let mut tx = crate::db::begin_unsynced(pool).await?;
        if !crate::rights::stream_free(&mut tx, &session.rights, session.id, id).await? {
            return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
        }
        if !crate::rights::unchanged(&mut tx, &session.rights).await? {
            return Err(playback_changed());
        }
        // Only the removal of the library has to wait for this. A stronger lock
        // would wait for each write of a scan and an analysis, and for other
        // starts. Who takes rights away locks the account, as `unchanged` does.
        sqlx::query(source_access!(
            "SELECT l.id",
            "AND f.content_stamp=$4 FOR KEY SHARE OF l"
        ))
        .bind(id)
        .bind(session.id)
        .bind(&session.digest)
        .bind(&stamp)
        .fetch_one(&mut *tx)
        .await?;
        if let Some((old, snapshot)) = stage {
            sqlx::query(files::active_ticket!(
                "SELECT p.id",
                "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND f.id=$4 AND p.file_stamp=$5
                 AND subtitle.stamp IS NOT DISTINCT FROM $6 FOR UPDATE OF p"
            ))
            .bind(old)
            .bind(session.id)
            .bind(&session.digest)
            .bind(id)
            .bind(&stamp)
            .bind(snapshot.runtime.subtitle_stamp())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(playback_changed)?;
        }
        if let Some((old, expected)) = &replacing {
            // Progress reports and replacements serialize on the same row.
            sqlx::query(files::active_ticket!("SELECT p.id",
                "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.last_observed_at IS NOT DISTINCT FROM $4
                 AND subtitle.stamp IS NOT DISTINCT FROM $5 FOR UPDATE OF p"))
                .bind(old).bind(session.id).bind(&session.digest).bind(expected.observed)
                .bind(expected.runtime.subtitle_stamp())
                .fetch_optional(&mut *tx).await?.ok_or_else(playback_changed)?;
            sqlx::query("DELETE FROM playback_sessions WHERE id=$1")
                .bind(old)
                .execute(&mut *tx)
                .await?;
        }
        let output = plan.output.as_ref();
        let mode = if plan.action == Action::Direct {
            "direct"
        } else {
            "transcode"
        };
        let external = plan.external_subtitle.as_ref();
        let (expires, ttl): (crate::Timestamp, i32) = sqlx::query_as(source_access!(
            "INSERT INTO playback_sessions (id,account_id,account_session_id,file_id,ticket_hash,file_stamp,expires_at,
                mode,container,video_codec,audio_codec,subtitle_codec,quality,video_stream_id,audio_stream_id,
                subtitle_stream_id,entity_id,part_start_ms,part_duration_ms,next_entity_id,heard_at,outside)
             SELECT $5,s.account_id,s.id,f.id,$6,f.content_stamp,least(s.expires_at,now()+interval '4 hours'),
                $7,$8,$9,$10,sub.codec,$11,v.id,au.id,sub.id,$12,$13,$14,
                (SELECT e.id FROM entities e JOIN libraries next_library ON next_library.id=e.library_id
                 JOIN library_access next_grant ON next_grant.library_id=e.library_id AND next_grant.account_id=s.account_id
                 WHERE e.id=$15 AND e.available AND next_library.removed_at IS NULL),
                CASE WHEN NOT $21 THEN clock_timestamp() END,$22",
            "AND f.content_stamp=$4
                AND ($16::integer IS NULL OR v.id IS NOT NULL)
                AND ($17::integer IS NULL OR au.id IS NOT NULL)
                AND (($18::integer IS NULL AND $19::uuid IS NULL) OR sub.id IS NOT NULL)
                AND ($12::uuid IS NULL OR EXISTS (SELECT FROM entity_files link JOIN entities e ON e.id=link.entity_id
                    WHERE link.file_id=f.id AND e.id=$12 AND e.library_id=l.id AND e.available))
             RETURNING expires_at,floor(extract(epoch FROM expires_at-created_at))::integer",
            "LEFT JOIN file_streams v ON v.file_id=f.id AND v.kind='video' AND v.source='embedded' AND v.stream_index=$16
             LEFT JOIN file_streams au ON au.file_id=f.id AND au.kind='audio' AND au.source='embedded' AND au.stream_index=$17
             LEFT JOIN file_streams sub ON sub.file_id=f.id AND sub.kind='subtitle'
                AND (CASE WHEN $19::uuid IS NULL THEN sub.source='embedded' AND sub.stream_index=$18
                          ELSE sub.id=$19 AND (sub.source='download' AND f.content_stamp=$20
                              OR sub.source='sidecar' AND EXISTS (SELECT FROM library_files asset
                                  WHERE asset.library_path_id=f.library_path_id AND asset.path=sub.external_path
                                    AND asset.class='sidecar'
                                    AND asset.status='ok' AND asset.content_stamp=$20)) END)"
        )).bind(id).bind(session.id).bind(&session.digest).bind(&stamp)
            .bind(playback).bind(account::digest(&token)).bind(mode)
            .bind(output.map_or(plan.container.as_str(), |value| value.container.as_str()))
            .bind(output.and_then(|value| value.video_codec.as_deref()).or(Some(plan.video_codec.as_str()).filter(|codec| !codec.is_empty())))
            .bind(output.and_then(|value| value.audio_codec.as_deref()).or(Some(plan.audio_codec.as_str()).filter(|codec| !codec.is_empty())))
            .bind(plan.quality_name()).bind(item).bind(part_start).bind(part_duration).bind(next)
            .bind(plan.video.map(|index| index as i32)).bind(plan.audio.map(|index| index as i32))
            .bind(plan.subtitle.map(|index| index as i32)).bind(external.map(|selection| selection.file_id))
            .bind(external.map(|selection| selection.revision.as_str())).bind(ahead)
            .bind(session.rights.from_outside)
            .fetch_optional(&mut *tx).await?.ok_or_else(playback_changed)?;
        let issued = live::Issued {
            session: session.id,
            copy_only,
            app,
            song,
        };
        saved::write(&mut tx, playback, &plan, &boundaries, video, &issued).await?;
        tx.commit().await?;
        live::register(
            playback,
            plan.clone(),
            boundaries,
            video.cloned(),
            issued,
            expires,
            slot,
        );
        if plan.video.is_some() && previous.is_none() {
            crate::jobs::media::played(pool, id, &stamp);
        }
        if let Some((old, _)) = replacing {
            clear(old);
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
        let styled = subtitle_url.is_some() && tracks::styled::offered(pool, playback).await?;
        let styled_url =
            |name| styled.then(|| format!("/v1/playback/{playback}/{name}?ticket={token}"));
        Ok(Started {
            styled_subtitle_url: styled_url("subtitles.ass"),
            subtitle_fonts_url: styled_url("fonts.json"),
            markers,
            id: playback,
            plan,
            url,
            subtitle_url,
            expires_in_seconds: ttl as u32,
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
            // The one variant in the master playlist of a copied stream.
            Some(0) if plan.segmented_mp4() => Ok(None),
            Some(n) if n < plan.renditions.len() => Ok(Some(n)),
            None if plan.renditions.is_empty() => Ok(None),
            _ => Err(hidden()),
        }
    }
}
#[derive(sqlx::FromRow)]
struct Delivery {
    account_id: Uuid,
    file_id: Uuid,
    subtitle_stamp: Option<String>,
    quiet: bool,
    #[sqlx(flatten)]
    file: files::LocalFile,
}

struct Live {
    account_id: Uuid,
    file_id: Uuid,
    file: files::LocalFile,
    runtime: std::sync::Arc<live::Runtime>,
}

impl std::ops::Deref for Live {
    type Target = live::Runtime;

    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

fn conversion_failed(live: &Live) -> ApiError {
    live.record(|stats| stats.error_code = Some("conversion_failed".into()));
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "conversion_failed")
}

fn playback_changed() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "playback_changed")
}

pub(in crate::http) use live::{Ended, open_playbacks, why_ended};

fn clear(id: Uuid) {
    live::remove(id);
    intent::discard(id);
    render::clear(id);
}

pub(super) fn check_direct_state(id: Uuid, subtitle_stamp: Option<&str>) -> Result<()> {
    live::require(id)?.check_subtitle_stamp(subtitle_stamp)
}

/// The same for a route that reads the file itself.
pub(super) fn check_full_file(id: Uuid, subtitle_stamp: Option<&str>) -> Result<()> {
    live::full_file(id)?.check_subtitle_stamp(subtitle_stamp)
}

pub(in crate::http) use playing::{end_long_pauses, heard, silent, still_there};
pub(crate) use playing::{playing, runs};

/// A subtitle file of a video, for the apps of a compatible API.
pub(super) async fn subtitle_file(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    track: Uuid,
    as_vtt: bool,
) -> Result<Vec<u8>> {
    tracks::stored(pool, account, file, track, as_vtt).await
}

/// The lines of such a file, for an app that draws them itself.
pub(in crate::http) use cues::lines as subtitle_lines;

/// The same for a text track inside the file, which FFprobe gave this number.
/// Always WebVTT.
pub(in crate::http) async fn embedded_subtitle(
    pool: &PgPool,
    session: &Session,
    file: Uuid,
    track: u32,
) -> Result<axum::body::Bytes> {
    let found = source(pool, session, file).await?;
    let streams = found.probe["streams"].as_array().ok_or_else(hidden)?;
    let codec = plan::select(streams, "subtitle", Some(track))
        .ok()
        .flatten()
        .and_then(|stream| stream["codec_name"].as_str());
    if !codec.is_some_and(plan::text_subtitle) {
        return Err(hidden());
    }
    require_ffmpeg().await?;
    let input = files::input(pool, &found.file).await?;
    let bytes = tracks::text(file, &found.file.stamp, track, input).await?;
    // Reading takes a while. The account may have lost the file meanwhile.
    files::open(pool, &found.file).await?;
    if source(pool, session, file).await?.file.stamp != found.file.stamp {
        return Err(playback_changed());
    }
    Ok(bytes)
}

pub(super) fn record_direct_bytes(id: Uuid, bytes: i64) {
    if let Some(runtime) = live::get(id) {
        runtime.record(|stats| stats.delivered_bytes = stats.delivered_bytes.saturating_add(bytes));
    }
}

/// The server itself reads the file of this playback, for a device. False when its
/// ticket opens it no longer.
pub(in crate::http) async fn still_read(pool: &PgPool, id: Uuid, ticket: &str) -> Result<bool> {
    recall(pool, id).await?;
    Ok(touch(pool, id, &account::digest(ticket)).await?)
}

async fn touch(pool: &PgPool, id: Uuid, digest: &[u8]) -> sqlx::Result<bool> {
    let Some(runtime) = live::get(id) else {
        return Ok(false);
    };
    let more_time = runtime.wants_more_time();
    // A later end must outlast a crash. The time of the last read need not.
    let mut tx = if more_time {
        pool.begin().await?
    } else {
        crate::db::begin_unsynced(pool).await?
    };
    let expires: Option<crate::Timestamp> = sqlx::query_scalar(concat!(
        "UPDATE playback_sessions own SET last_read_at=clock_timestamp(),
            expires_at=CASE WHEN $4 THEN greatest(own.expires_at,
                (SELECT least(signed.expires_at,now()+interval '4 hours')
                 FROM account_sessions signed WHERE signed.id=own.account_session_id))
                ELSE own.expires_at END
         WHERE own.id IN (",
        files::active_ticket!(
            "SELECT p.id",
            "AND p.id=$1 AND p.ticket_hash=$2 AND subtitle.stamp IS NOT DISTINCT FROM $3"
        ),
        ") RETURNING own.expires_at"
    ))
    .bind(id)
    .bind(digest)
    .bind(runtime.subtitle_stamp())
    .bind(more_time)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(expires) = expires.filter(|_| more_time) {
        runtime.lives_until(expires);
    }
    Ok(expires.is_some())
}

async fn load(pool: &PgPool, id: Uuid, key: &Key) -> Result<Live> {
    if key.ticket.len() != 64 || !key.ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unauthorized());
    }
    let delivery: Delivery = sqlx::query_as(files::active_ticket!(
        "SELECT p.account_id,p.file_id,f.library_path_id,f.path,f.content_stamp AS stamp,f.container,subtitle.stamp AS subtitle_stamp,
         (a.max_streams IS NOT NULL OR p.outside) AND coalesce(p.last_read_at,p.created_at)<=clock_timestamp()-interval '60 seconds' AS quiet",
        "AND p.id=$1 AND p.ticket_hash=$2 AND p.container IS NOT NULL"
    ))
    .bind(id).bind(account::digest(&key.ticket)).fetch_one(pool).await?;
    recall(pool, id).await?;
    let runtime = live::full_file(id)?;
    if delivery.quiet && !crate::rights::resume_stream(pool, id).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    runtime.check_subtitle_stamp(delivery.subtitle_stamp.as_deref())?;
    Ok(Live {
        account_id: delivery.account_id,
        file_id: delivery.file_id,
        file: delivery.file,
        runtime,
    })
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
struct Part {
    id: Uuid,
    /// A zero-based segment number followed by .ts, or by .m4s for copied
    /// video in MP4. The name init.mp4 returns the MP4 initialization segment.
    part: String,
}

async fn segment(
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

/// A picture from the ready-made sheets beside a video.
async fn beside(pool: &PgPool, id: Uuid, at_ms: u64) -> Option<Vec<u8>> {
    let read = async {
        let Some(sheets) = Sheets::find(pool, id).await? else {
            return Ok(None);
        };
        sheets.picture(pool, at_ms).await.map(Some)
    };
    read.await.unwrap_or_else(|error: anyhow::Error| {
        tracing::debug!(%id, "cannot read a seek-bar picture beside the video: {error:#}");
        None
    })
}

async fn end(
    pool: &PgPool,
    id: Uuid,
    session: Option<&[u8]>,
    admin: Option<&Admin>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let mut player = None;
    if let Some(actor) = admin {
        super::admin::audit(&mut tx, actor, "playback.stopped", id).await?;
        // Look before the row goes.
        player = player_on_title(&mut tx, id).await?;
    }
    sqlx::query(
        "DELETE FROM playback_sessions p WHERE p.id=$1 AND p.container IS NOT NULL
         AND ($2::bytea IS NULL OR EXISTS (SELECT FROM account_sessions s
             WHERE s.id=p.account_session_id AND s.token_hash=$2 AND s.revoked_at IS NULL
               AND s.expires_at>clock_timestamp())) RETURNING p.file_id",
    )
    .bind(id)
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if admin.is_some() {
        live::ended(id, live::Ended::Stopped);
    }
    clear(id);
    if let Some((account, session)) = player {
        let stop = players::Instruction::Control(players::Command::Stop {});
        players::send_to(account, session, stop);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The account and sign-in of the player, if it has this session's title open.
/// Ending a leftover or preloaded session must not stop anything else.
async fn player_on_title(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
) -> sqlx::Result<Option<(Uuid, Uuid)>> {
    let Some((account, session)) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT account_id,account_session_id FROM playback_sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let Some(item) = players::open_item(account, session) else {
        return Ok(None);
    };
    // A session of a plain file names no title. Any title of the file matches.
    let same: bool = sqlx::query_scalar(concat!(
        "SELECT CASE WHEN p.entity_id IS NULL
             THEN EXISTS (SELECT FROM entity_files l WHERE l.file_id=p.file_id AND l.entity_id=$2)
             ELSE p.entity_id=$2 OR ",
        crate::http::client::same_recording!("p.entity_id", "$2"),
        " END FROM playback_sessions p WHERE p.id=$1"
    ))
    .bind(id)
    .bind(item)
    .fetch_one(conn)
    .await?;
    Ok(same.then_some((account, session)))
}

// A direct player may have the whole file buffered by the time an administrator
// stops it. Check the original login and ticket without reading any media.
async fn check(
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

fn invalid_input() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum PlaybackCommand {
    Pause {},
    Play {},
    Message {
        /// From 1 to 300 characters after trimming. Newlines are the only
        /// control characters allowed.
        text: String,
    },
}

async fn command_player(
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
    super::admin::audit(&mut tx, &actor, action, format!("{username}: {title}")).await?;
    if !players::send_to(account, session, command) {
        return Err(ApiError::new(StatusCode::CONFLICT, "player_unreachable"));
    }
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Serialize, JsonSchema)]
struct Playback {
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

async fn list(session: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Playback>>> {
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
            ELSE (SELECT h.position FROM entity_progress h WHERE h.account_id=p.account_id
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
