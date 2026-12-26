//! Styled (ASS) subtitles and the fonts attached to a video, for players that draw
//! them themselves. Extracted copies stay under the data directory, never beside the media.
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore};
use uuid::Uuid;

use super::super::{Key, Live, Result, bad, hidden, load, playback_changed, ticketed};
use crate::{
    http::{
        ApiError, Problem,
        client::Identity,
        files,
        openapi::{media_types, text_media_type},
    },
    library::{probe, volume::MediaInput},
};

const MAX_ASS: u64 = 16 << 20;
const MAX_FONTS: usize = 64;
const MAX_FONT: u64 = 32 << 20;
const MAX_FONT_BYTES: u64 = 128 << 20;
const MAX_CACHE: u64 = 1 << 30;
/// Extraction reads the whole video, which takes a while on a share.
const EXTRACT: Duration = Duration::from_secs(30 * 60);
static EXTRACTIONS: Semaphore = Semaphore::const_new(2);

pub(in crate::http::playback) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/playback/{id}/subtitles.ass",
            get_with(subtitle, |op| {
                ticketed(op)
                    .id("playbackStyledSubtitles")
                    .tag("Playback")
                    .summary("Read the selected ASS subtitle with its styles, in file time")
                    .response_with::<200, String, _>(|r| text_media_type(r, "text/x-ssa"))
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/fonts.json",
            get_with(fonts, |op| {
                ticketed(op)
                    .id("playbackSubtitleFonts")
                    .tag("Playback")
                    .summary("List the fonts attached to the playing file")
                    .response::<200, Json<Vec<SubtitleFont>>>()
                    .response::<409, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/playback/{id}/fonts/{index}",
            get_with(font, |op| {
                ticketed(op)
                    .id("playbackSubtitleFont")
                    .tag("Playback")
                    .summary("Read one attached font")
                    .response_with::<200, axum::body::Bytes, _>(|r| {
                        media_types(r, &["font/ttf", "font/otf", "font/collection", "font/woff"])
                    })
                    .response::<409, Json<Problem>>()
            }),
        )
}

/// Whether the session's selected subtitle can be read with its styles.
pub(in crate::http::playback) async fn offered(
    pool: &PgPool,
    playback: Uuid,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM playback_sessions p WHERE p.id=$1
         AND lower(p.subtitle_codec) IN ('ass','ssa')
         AND NOT EXISTS (SELECT FROM file_streams s
             WHERE s.id=p.subtitle_stream_id AND s.source='download'))",
    )
    .bind(playback)
    .fetch_one(pool)
    .await
}

/// The session, if it still plays a styled subtitle that the client draws.
async fn styled(pool: &PgPool, id: Uuid, key: &Key) -> Result<Live> {
    let live = load(pool, id, key).await?;
    if key.rendition.is_some()
        || !super::needs_vtt(&live.plan)
        || !offered(pool, id).await.map_err(ApiError::unavailable)?
    {
        return Err(hidden());
    }
    Ok(live)
}

/// A player that leaves drops its request. The extraction still finishes and fills
/// the cache, so the next request finds it.
async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(work).await.map_err(ApiError::unavailable)?
}

async fn embedded(pool: PgPool, live: Arc<Live>, stream: u32) -> Result<Vec<u8>> {
    let folder = folder(&live);
    let cached = folder.join(format!("{stream}.ass"));
    if let Ok(bytes) = tokio::fs::read(&cached).await {
        return Ok(bytes);
    }
    let _slot = EXTRACTIONS.acquire().await.map_err(ApiError::unavailable)?;
    if let Ok(bytes) = tokio::fs::read(&cached).await {
        return Ok(bytes);
    }
    let input = files::input(&pool, &live.file).await?;
    let bytes = extract(&input, stream).await?;
    files::open(&pool, &live.file).await?;
    keep(&folder, cached, bytes.clone()).await;
    Ok(bytes)
}

/// The sign-in, the grant and the file must still hold after slow work.
async fn recheck(pool: &PgPool, id: Uuid, key: &Key, live: &Live) -> Result<()> {
    files::open(pool, &live.file).await?;
    if load(pool, id, key).await?.runtime.revision != live.runtime.revision {
        return Err(playback_changed());
    }
    Ok(())
}

fn reply(kind: &'static str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    )
        .into_response()
}

async fn subtitle(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = Arc::new(styled(&pool, id, &key).await?);
    let bytes = if let Some(selection) = &live.plan.external_subtitle {
        let row = super::checked_sidecar(&pool, live.account_id, live.file_id, selection).await?;
        if super::sidecar_codec(&row.file.path) != Some("ass") {
            return Err(hidden());
        }
        let reader = files::open(&pool, &row.file).await?;
        let mut bytes = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(15),
            reader
                .take(super::render::MAX_SIDECAR + 1)
                .read_to_end(&mut bytes),
        )
        .await
        .map_err(ApiError::unavailable)?
        .map_err(ApiError::unavailable)?;
        if bytes.len() as u64 > super::render::MAX_SIDECAR || std::str::from_utf8(&bytes).is_err() {
            return Err(bad("unsupported_subtitle"));
        }
        super::checked_sidecar(&pool, live.account_id, live.file_id, selection).await?;
        bytes
    } else {
        let stream = live.plan.subtitle.ok_or_else(hidden)?;
        detached(embedded(pool.clone(), live.clone(), stream)).await?
    };
    recheck(&pool, id, &key, &live).await?;
    Ok(reply("text/x-ssa; charset=utf-8", bytes))
}

fn inspector(program: &str, input: &MediaInput) -> Command {
    let mut command = Command::new(program);
    command.args([
        "-v",
        "error",
        "-protocol_whitelist",
        input.protocols(),
        "-format_whitelist",
        probe::FORMATS,
    ]);
    command
}

/// FFmpeg can end without an error after the file broke off. What it wrote by
/// then is only a part and must not stay on disk.
fn whole(input: &MediaInput) -> Result<()> {
    if input.unbroken() {
        return Ok(());
    }
    Err(ApiError::unavailable("the file broke off"))
}

async fn extract(input: &MediaInput, stream: u32) -> Result<Vec<u8>> {
    let copy = ["-c", "copy", "-f", "ass"];
    let text = super::indexed(input, stream, &copy, MAX_ASS).await;
    if let Some(text) = text.map_err(ApiError::unavailable)? {
        return Ok(text);
    }
    let mut command = inspector("ffmpeg", input);
    command.args(["-nostdin", "-i"]).arg(input).args([
        "-map",
        &format!("0:{stream}"),
        "-c",
        "copy",
        "-f",
        "ass",
        "pipe:1",
    ]);
    let text = probe::output_with_timeout(command, MAX_ASS, EXTRACT)
        .await
        .map_err(ApiError::unavailable)?;
    whole(input)?;
    text.filter(|data| !data.is_empty())
        .ok_or_else(|| bad("unsupported_subtitle"))
}

fn folder(live: &Live) -> PathBuf {
    place(live.file_id, &live.file.stamp)
}

/// What was read from this version of a file. A new version has its own folder.
fn place(file: Uuid, stamp: &str) -> PathBuf {
    crate::storage::dir("styled-subtitles").join(name(file, stamp))
}

pub(crate) fn name(file: Uuid, stamp: &str) -> String {
    hex::encode(crate::account::digest(&format!("{file}:{stamp}")))
}

/// The finished text of a track, when it was read before.
pub(super) async fn text(file: Uuid, stamp: &str, track: u32) -> Option<Vec<u8>> {
    let path = place(file, stamp).join(format!("{track}.vtt"));
    tokio::fs::read(path).await.ok()
}

pub(super) async fn keep_text(file: Uuid, stamp: &str, track: u32, bytes: Vec<u8>) {
    let folder = place(file, stamp);
    keep(&folder, folder.join(format!("{track}.vtt")), bytes).await;
}

/// A failed cache write only costs the next request another extraction.
async fn keep(folder: &std::path::Path, path: PathBuf, bytes: Vec<u8>) {
    let folder = folder.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&folder)?;
        let mut file = tempfile::NamedTempFile::new_in(&folder)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.persist(path)?;
        prune(&folder)
    })
    .await;
}

/// Drop the oldest videos' copies once the cache is over its limit.
fn prune(current: &std::path::Path) -> std::io::Result<()> {
    let Some(root) = current.parent() else {
        return Ok(());
    };
    let mut entries = Vec::new();
    let mut total = 0;
    for entry in std::fs::read_dir(root)?.flatten() {
        let size: u64 = std::fs::read_dir(entry.path())?
            .flatten()
            .filter_map(|file| file.metadata().ok())
            .map(|file| file.len())
            .sum();
        total += size;
        entries.push((entry.metadata()?.modified()?, size, entry.path()));
    }
    entries.sort_by_key(|entry| entry.0);
    for (_, size, path) in entries {
        if total <= MAX_CACHE {
            break;
        }
        if path != current {
            std::fs::remove_dir_all(path)?;
            total -= size;
        }
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct Attachment {
    index: u32,
    name: String,
    kind: String,
}

#[derive(Serialize, JsonSchema)]
struct SubtitleFont {
    name: String,
    url: String,
}

fn font_kind(name: &str, mime: &str) -> Option<&'static str> {
    match name.rsplit('.').next()?.to_ascii_lowercase().as_str() {
        "ttf" => Some("font/ttf"),
        "otf" => Some("font/otf"),
        "ttc" => Some("font/collection"),
        "woff" => Some("font/woff"),
        "woff2" => Some("font/woff2"),
        _ if mime.contains("truetype") => Some("font/ttf"),
        _ if mime.contains("opentype") => Some("font/otf"),
        _ => None,
    }
}

/// The attached fonts, extracted to the cache on first use.
async fn attachments(pool: PgPool, live: Arc<Live>) -> Result<Vec<Attachment>> {
    let folder = folder(&live);
    let manifest = folder.join("fonts.json");
    let cached = || async {
        let bytes = tokio::fs::read(&manifest).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    if let Some(fonts) = cached().await {
        return Ok(fonts);
    }
    let _slot = EXTRACTIONS.acquire().await.map_err(ApiError::unavailable)?;
    if let Some(fonts) = cached().await {
        return Ok(fonts);
    }
    let input = files::input(&pool, &live.file).await?;
    let mut command = inspector("ffprobe", &input);
    command
        .args([
            "-select_streams",
            "t",
            "-show_entries",
            "stream=index,extradata_size:stream_tags=filename,mimetype",
            "-of",
            "json",
        ])
        .arg(&input);
    let listed = probe::output_with_timeout(command, 1 << 20, EXTRACT)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| bad("unsupported_subtitle"))?;
    let listed: Value = serde_json::from_slice(&listed).map_err(ApiError::unavailable)?;

    std::fs::create_dir_all(&folder).map_err(ApiError::unavailable)?;
    let scratch = tempfile::tempdir_in(&folder).map_err(ApiError::unavailable)?;
    // Names come from the file, so they are never used as paths.
    let mut wanted = Vec::new();
    let mut total = 0;
    for stream in listed["streams"].as_array().into_iter().flatten() {
        let name = stream["tags"]["filename"].as_str().unwrap_or_default();
        let mime = stream["tags"]["mimetype"].as_str().unwrap_or_default();
        let (Some(index), Some(size), Some(kind)) = (
            stream["index"].as_u64().and_then(|i| u32::try_from(i).ok()),
            stream["extradata_size"].as_u64(),
            font_kind(name, mime),
        ) else {
            continue;
        };
        if size > MAX_FONT || total + size > MAX_FONT_BYTES || wanted.len() >= MAX_FONTS {
            continue;
        }
        if wanted
            .iter()
            .any(|(font, _): &(Attachment, u64)| font.index == index)
        {
            continue;
        }
        total += size;
        let name = name.chars().filter(|c| !c.is_control()).take(200).collect();
        let kind = kind.to_owned();
        wanted.push((Attachment { index, name, kind }, size));
    }
    if !wanted.is_empty() {
        let mut command = inspector("ffmpeg", &input);
        command.arg("-nostdin");
        for (font, _) in &wanted {
            command
                .arg(format!("-dump_attachment:{}", font.index))
                .arg(scratch.path().join(font.index.to_string()));
        }
        // Without an output FFmpeg writes the attachments, then reports failure.
        command
            .arg("-i")
            .arg(&input)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        tokio::time::timeout(EXTRACT, command.status())
            .await
            .map_err(ApiError::unavailable)?
            .map_err(ApiError::unavailable)?;
    }
    whole(&input)?;
    files::open(&pool, &live.file).await?;
    let mut fonts = Vec::new();
    for (font, size) in wanted {
        let from = scratch.path().join(font.index.to_string());
        if std::fs::metadata(&from).is_ok_and(|file| file.len() == size) {
            std::fs::rename(from, folder.join(font.index.to_string()))
                .map_err(ApiError::unavailable)?;
            fonts.push(font);
        }
    }
    drop(scratch);
    let bytes = serde_json::to_vec(&fonts).map_err(ApiError::unavailable)?;
    keep(&folder, manifest, bytes).await;
    Ok(fonts)
}

async fn fonts(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = Arc::new(styled(&pool, id, &key).await?);
    let fonts: Vec<_> = detached(attachments(pool.clone(), live.clone()))
        .await?
        .into_iter()
        .map(|font| SubtitleFont {
            url: format!(
                "/v1/playback/{id}/fonts/{}?ticket={}",
                font.index, key.ticket
            ),
            name: font.name,
        })
        .collect();
    recheck(&pool, id, &key, &live).await?;
    Ok(([(header::CACHE_CONTROL, "private, no-store")], Json(fonts)).into_response())
}

#[derive(Deserialize, JsonSchema)]
struct FontPath {
    id: Uuid,
    index: u32,
}

async fn font(
    State(pool): State<PgPool>,
    Path(FontPath { id, index }): Path<FontPath>,
    Query(key): Query<Key>,
) -> Result<Response> {
    let live = Arc::new(styled(&pool, id, &key).await?);
    let font = detached(attachments(pool.clone(), live.clone()))
        .await?
        .into_iter()
        .find(|font| font.index == index)
        .ok_or_else(hidden)?;
    let bytes = tokio::fs::read(folder(&live).join(index.to_string()))
        .await
        .map_err(ApiError::unavailable)?;
    recheck(&pool, id, &key, &live).await?;
    let kind = match font.kind.as_str() {
        "font/otf" => "font/otf",
        "font/collection" => "font/collection",
        "font/woff" => "font/woff",
        "font/woff2" => "font/woff2",
        _ => "font/ttf",
    };
    Ok(reply(kind, bytes))
}
