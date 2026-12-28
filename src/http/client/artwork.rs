//! Serve authenticated artwork from the file inventory and catalog details.
mod backdrops;
mod cache;
mod choice;
mod covers;
mod embedded;
mod extras;
#[macro_use]
mod library;
mod palette;
mod pictures;
mod provider;
mod sources;
mod upload;
mod vector;

pub(in crate::http) use choice::{Beside as BesideFile, beside};
pub(in crate::http) use extras::extra_pictures;
pub(in crate::http) use pictures::{
    PictureQuery, address_source, cover_address, credit_portraits, portrait, portrait_picture,
    poster_address, slot_address, still_address, still_text_address,
};
pub(super) use pictures::{further, release_cover};
pub(crate) use pictures::{item_pictures, person_portrait};
pub(crate) use upload::sweep_uploads;
pub(in crate::http) use upload::{prune_uploads, save_upload};

/// The address of an uploaded playlist cover. It changes with the picture.
pub(in crate::http) fn cover_url(playlist: Uuid, value: &str) -> String {
    format!(
        "/v1/playlists/playlist-{playlist}/cover?v={}",
        revision(Role::Cover.name(), value)
    )
}

/// Serve a sized preview of an uploaded picture. The caller checks access and
/// reads `value` from the database, never from the request.
pub(in crate::http) async fn upload_preview(
    value: &str,
    query: PreviewQuery,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let role = Role::Cover;
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let missing = || ApiError::new(StatusCode::NOT_FOUND, "artwork_missing");
    let data = upload::read(value).await.ok_or_else(missing)?;
    let original = Original::new(data, role, width, false)
        .await
        .ok_or_else(missing)?;
    respond(original.preview, value, role, query.v.as_deref(), headers)
}

pub(crate) use library::sweep;

pub(crate) use covers::{rejudge as rejudge_covers, run as judge_covers};
use std::{io::Cursor, sync::LazyLock};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Limits,
    imageops::FilterType,
};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{Session, hidden, protected};
use crate::http::{
    ApiError, Problem,
    openapi::{media_types, request_header, response_header},
};

const MAX_SOURCE_BYTES: usize = 20_000_000;
/// When a client last asked for a picture, so that someone is browsing.
static ASKED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
const BROWSING: std::time::Duration = std::time::Duration::from_secs(60);

fn note_browsing() {
    *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

/// Whether someone plays or browses now. Previews made ahead wait for that.
/// Browsing is only seen by the process that serves it.
pub(crate) async fn in_use(pool: &PgPool) -> sqlx::Result<bool> {
    let browsing = ASKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|at| at.elapsed() < BROWSING);
    if browsing {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM playback_sessions
         WHERE expires_at>clock_timestamp()
           AND last_read_at>clock_timestamp()-interval '2 minutes')",
    )
    .fetch_one(pool)
    .await
}

const WIDTHS: [u32; 9] = [96, 160, 240, 320, 480, 640, 960, 1280, 1920];
static RESIZERS: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new((std::thread::available_parallelism().map_or(1, usize::from) / 2).max(1))
});

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Role {
    Poster,
    Backdrop,
    Logo,
    Still,
    Cover,
    Portrait,
    Cutout,
    Clearart,
    Banner,
    Wide,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Poster => "poster",
            Self::Backdrop => "backdrop",
            Self::Logo => "logo",
            Self::Still => "still",
            Self::Cover => "cover",
            Self::Portrait => "portrait",
            Self::Cutout => "cutout",
            Self::Clearart => "clearart",
            Self::Banner => "banner",
            Self::Wide => "wide",
        }
    }

    fn slot(self) -> &'static str {
        match self {
            Self::Cover | Self::Portrait => "poster",
            _ => self.name(),
        }
    }

    fn default_width(self) -> u32 {
        match self {
            Self::Poster | Self::Cover => 480,
            Self::Portrait => 320,
            Self::Still | Self::Logo => 640,
            Self::Cutout | Self::Clearart => 960,
            Self::Backdrop | Self::Banner | Self::Wide => 1280,
        }
    }
}

/// A full-size source image and the preview generated from it.
struct Original {
    data: Vec<u8>,
    preview: Bytes,
    /// Keep a copy in the item folder. Sidecars stay next to the media.
    copy: bool,
}

impl Original {
    fn encode(data: Vec<u8>, role: Role, width: u32, copy: bool) -> Option<Self> {
        let preview = encode(&data, role, width)?;
        Some(Self {
            data,
            preview,
            copy,
        })
    }

    async fn new(data: Vec<u8>, role: Role, width: u32, copy: bool) -> Option<Self> {
        let slot = RESIZERS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            Self::encode(data, role, width, copy)
        })
        .await
        .ok()
        .flatten()
    }
}

#[derive(Deserialize, JsonSchema)]
struct ArtworkPath {
    id: Uuid,
    role: Role,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct PreviewQuery {
    /// Requested width in pixels. The server selects the nearest preview size.
    w: Option<u32>,
    /// Source revision from the browse response.
    v: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ItemQuery {
    /// Requested width in pixels. The server selects the nearest preview size.
    w: Option<u32>,
    /// Source revision from the browse response.
    v: Option<String>,
    /// A local extra of this movie or series, for the `still` role.
    extra: Option<Uuid>,
    /// One further picture of the item, from the answer that named it, such as
    /// a listed backdrop or a cast photo.
    pick: Option<String>,
}

fn snap(width: u32) -> u32 {
    WIDTHS
        .into_iter()
        .min_by_key(|w| w.abs_diff(width))
        .unwrap_or(96)
}

fn revision(role: &str, source: &str) -> String {
    let digest = Sha256::digest(format!("{role}\n{source}"));
    hex::encode(&digest[..6])
}

/// Build a relative preview URL. Its revision is the first 12 hexadecimal
/// digits of SHA-256 over `role + "\n" + source`. Use the selected provider URL
/// or `file:{file_id}:{size}:{mtime}` with decimal bytes and nanoseconds.
pub fn preview_url(item_id: Uuid, role: &str, width: u32, source: &str) -> String {
    format!(
        "/v1/items/{item_id}/artwork/{role}?w={}&v={}",
        snap(width),
        revision(role, source)
    )
}

/// The address of a provider poster, when it is from a host that the server reads.
pub(in crate::http) fn remote_poster_source(image: &serde_json::Value) -> Option<String> {
    super::display::image_url(image, "poster")
}

/// The revision and width part of a poster path for a film that is in no library.
pub(in crate::http) fn remote_poster_query(source: &str) -> String {
    let role = Role::Poster;
    format!(
        "w={}&v={}",
        role.default_width(),
        revision(role.name(), source)
    )
}

/// Serve the poster of a film that is in no library. The caller checks access
/// and takes `source` from a provider record, never from the request.
pub(in crate::http) async fn remote_poster(
    tmdb: u64,
    source: &str,
    query: PreviewQuery,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let role = Role::Poster;
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let place = library::Place::external(tmdb);
    let render = || async {
        let original = provider::original(source, role, width).await?;
        Some(Original {
            copy: false,
            ..original
        })
    };
    let bytes = cache::get_or_render(&place, source, role, width, render)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    respond(bytes, source, role, query.v.as_deref(), headers)
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(palette::routes())
        .merge(backdrops::routes())
        .api_route(
            "/v1/pictures/artwork/{role}",
            get_with(pictures::read_shared, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("pictureArtwork")
                    .tag("Library")
                    .summary("Read a sized picture that belongs to no library title")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
            }),
        )
        .api_route(
            "/v1/items/{id}/artwork/{role}",
            get_with(preview, |op| {
                request_header(op, "If-None-Match", "Entity tag from an earlier preview.")
                    .with(protected)
                    .id("itemArtwork")
                    .tag("Library")
                    .summary("Read a sized artwork preview from a granted library")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(r, "ETag", "Entity tag for the returned preview.")
                            .with(|r| media_types(r, &["image/webp"]))
                            .description("Sized WebP image")
                    })
                    .response_with::<304, (), _>(|r| {
                        response_header(r, "ETag", "Entity tag for the matching preview.")
                            .description("The preview matches If-None-Match")
                    })
                    .response::<400, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
}

async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Path(ArtworkPath { id, role }): Path<ArtworkPath>,
    Query(query): Query<ItemQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    note_browsing();
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let item = sources::Item::get(&pool, id, session.user)
        .await?
        .ok_or_else(hidden)?;
    let mut stale = false;
    let found = match query.extra {
        None if let Some(pick) = &query.pick => {
            match pictures::read(&item, id, role, pick, width).await {
                Some(found) => Some(found),
                None if matches!(role, Role::Backdrop) => {
                    backdrops::read(&pool, &item, id, pick, width).await?
                }
                None => choice::read(&pool, &item, id, role, pick, width).await?,
            }
        }
        None => image_for(&pool, &item, id, role, width, &mut stale).await?,
        Some(extra) if matches!(role, Role::Still) => {
            let series = match item.kind.as_str() {
                "movie" => false,
                "tv" | "anime" => true,
                _ => return Err(hidden()),
            };
            let belongs = async {
                let list = crate::library::extras::list(&pool, item.library_id(), id, series, None)
                    .await?;
                Ok(list.iter().any(|found| found.id == extra))
            };
            extras::read(&pool, &item, extra, width, belongs).await?
        }
        Some(_) => None,
    };
    let (bytes, identity) =
        found.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    let mut response = respond(bytes, &identity, role, query.v.as_deref(), &headers)?;
    if stale {
        // The chosen picture should be asked for again soon.
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("private, max-age=60"),
        );
    }
    Ok(response)
}

async fn image_for(
    pool: &PgPool,
    item: &sources::Item,
    id: Uuid,
    role: Role,
    width: u32,
    // Set when another picture stands in for one that cannot be read now.
    stale: &mut bool,
) -> sqlx::Result<Option<(Bytes, String)>> {
    let Some(place) = item.place(role) else {
        return Ok(None);
    };
    // A choice made in Heya comes first. For movies and series, the files
    // beside the media come next, and downloaded artwork follows them.
    let mut stored = item.provider(role);
    if let Some((value, true)) = &stored
        && value.starts_with("file:")
    {
        for source in item.local_sources(pool, id, role).await? {
            if choice::value(&source) == *value {
                let identity = source.identity();
                let render = || source.original(pool, role, width);
                let found = cache::get_or_render(&place, &identity, role, width, render).await;
                if let Some(bytes) = found {
                    return Ok(Some((bytes, identity)));
                }
            }
        }
        // The chosen file is gone or cannot be read.
        stored = item.automatic(role);
    }
    // Then the picture that was judged better than the provider's.
    if let Some((_, false)) = &stored {
        match judged(pool, item, id, role, width, &place).await? {
            Judged::Picture(bytes, identity) => return Ok(Some((bytes, identity))),
            Judged::Unreadable => *stale = true,
            Judged::None => {}
        }
    }
    let after_sidecars =
        item.sidecars_first() && stored.as_ref().is_some_and(|(_, chosen)| !chosen);
    let download = || async {
        let (identity, _) = stored.as_ref()?;
        let render = || async {
            if identity.starts_with("upload:") {
                Original::new(upload::read(identity).await?, role, width, false).await
            } else {
                provider::original(identity, role, width).await
            }
        };
        let bytes = cache::get_or_render(&place, identity, role, width, render).await?;
        Some((bytes, identity.clone()))
    };
    if !after_sidecars && let Some(found) = download().await {
        return Ok(Some(found));
    }
    for source in item.local_sources(pool, id, role).await? {
        let identity = source.identity();
        let render = || source.original(pool, role, width);
        if let Some(bytes) = cache::get_or_render(&place, &identity, role, width, render).await {
            return Ok(Some((bytes, identity)));
        }
    }
    if after_sidecars {
        return Ok(download().await);
    }
    Ok(None)
}

/// A picture of a title that Heya shows, for the folder of its media.
#[cfg(unix)]
pub(crate) struct Shown {
    /// poster, backdrop, logo or still.
    pub(crate) slot: &'static str,
    pub(crate) source: String,
    /// Somebody else's picture of this kind is there already.
    pub(crate) beside: bool,
    /// The original, when it is stored here.
    pub(crate) data: Option<Vec<u8>>,
}

#[cfg(unix)]
impl Shown {
    pub(crate) fn extension(&self) -> &'static str {
        self.data.as_deref().map_or("jpg", library::extension)
    }
}

#[cfg(unix)]
pub(crate) async fn shown(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Shown>> {
    let Some(item) = sources::Item::any(pool, id).await? else {
        return Ok(Vec::new());
    };
    let roles: &[Role] = match item.kind.as_str() {
        "movie" | "tv" | "anime" => &[Role::Poster, Role::Backdrop, Role::Logo],
        "season" => &[Role::Poster],
        "episode" => &[Role::Still],
        "album" => &[Role::Cover],
        "artist" => &[Role::Portrait, Role::Backdrop, Role::Logo],
        _ => &[],
    };
    let mut found = Vec::new();
    for &role in roles {
        let Some(place) = item.place(role) else {
            continue;
        };
        let better: Option<String> = if matches!(role, Role::Cover) {
            sqlx::query_scalar(
                "SELECT url FROM music_cover_choices WHERE entity_id=$1 AND url IS NOT NULL",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
        } else {
            None
        };
        let source = match (item.provider(role), better) {
            (Some((source, true)), _) | (_, Some(source)) | (Some((source, _)), None) => source,
            (None, None) => continue,
        };
        // It lies there already.
        if source.starts_with("file:") {
            continue;
        }
        let beside = item.local_sources(pool, id, role).await?;
        let beside = beside.iter().any(sources::Source::beside);
        let data = if source.starts_with("upload:") {
            upload::read(&source).await
        } else {
            let source = source.clone();
            tokio::task::spawn_blocking(move || library::original(&place, &source))
                .await
                .unwrap_or_default()
        };
        found.push(Shown {
            slot: role.slot(),
            source,
            beside,
            data,
        });
    }
    Ok(found)
}

enum Judged {
    None,
    Unreadable,
    Picture(Bytes, String),
}

/// The cover that `heya library covers` chose instead of the current one.
async fn judged(
    pool: &PgPool,
    item: &sources::Item,
    id: Uuid,
    role: Role,
    width: u32,
    place: &library::Place,
) -> sqlx::Result<Judged> {
    if !matches!(role, Role::Cover) || item.kind != "album" {
        return Ok(Judged::None);
    }
    let choice: Option<(Option<Uuid>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT library_path_id,path,url FROM music_cover_choices
         WHERE entity_id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let (identity, source) = match choice {
        Some((_, _, Some(url))) => (url, None),
        Some((Some(root), Some(path), None)) => {
            let mut sources = item.local_sources(pool, id, role).await?.into_iter();
            let Some(source) = sources.find(|s| s.place() == (root, path.clone())) else {
                return Ok(Judged::Unreadable);
            };
            (source.identity(), Some(source))
        }
        _ => return Ok(Judged::None),
    };
    let render = || async {
        match &source {
            Some(source) => source.original(pool, role, width).await,
            None => provider::original(&identity, role, width).await,
        }
    };
    let bytes = cache::get_or_render(place, &identity, role, width, render).await;
    Ok(match bytes {
        Some(bytes) => Judged::Picture(bytes, identity),
        None => Judged::Unreadable,
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::http) enum PictureFormat {
    Webp,
    /// JPEG, or PNG for a picture that one can see through.
    Older,
}

/// A sized picture for a compatible API.
pub(in crate::http) struct Picture {
    pub data: Bytes,
    pub mime: &'static str,
}

impl Picture {
    pub(in crate::http) fn etag(&self) -> String {
        format!("\"{}\"", hex::encode(Sha256::digest(&self.data)))
    }

    async fn new(data: Bytes, format: PictureFormat) -> Option<Self> {
        if format == PictureFormat::Webp {
            return Some(Self {
                data,
                mime: "image/webp",
            });
        }
        let slot = RESIZERS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            Self::older(&data)
        })
        .await
        .ok()
        .flatten()
    }

    fn older(webp: &[u8]) -> Option<Self> {
        let image = image::load_from_memory_with_format(webp, ImageFormat::WebP).ok()?;
        let clear = image.color().has_alpha() && image.pixels().any(|(_, _, pixel)| pixel[3] < 255);
        let mut output = Cursor::new(Vec::new());
        let mime = if clear {
            image.write_to(&mut output, ImageFormat::Png).ok()?;
            "image/png"
        } else {
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 88);
            image.into_rgb8().write_with_encoder(encoder).ok()?;
            "image/jpeg"
        };
        Some(Self {
            data: output.into_inner().into(),
            mime,
        })
    }
}

/// The picture of an item that the account can open, by the name of its role.
pub(in crate::http) async fn picture(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    role: &str,
    width: Option<u32>,
    format: PictureFormat,
) -> sqlx::Result<Option<Picture>> {
    let role = match role {
        "poster" => Role::Poster,
        "backdrop" => Role::Backdrop,
        "logo" => Role::Logo,
        "still" => Role::Still,
        "cover" => Role::Cover,
        "portrait" => Role::Portrait,
        _ => return Ok(None),
    };
    note_browsing();
    let Some(item) = sources::Item::get(pool, id, account).await? else {
        return Ok(None);
    };
    let width = snap(width.unwrap_or_else(|| role.default_width()));
    Ok(
        match image_for(pool, &item, id, role, width, &mut false).await? {
            Some((data, _)) => Picture::new(data, format).await,
            None => None,
        },
    )
}

/// Use the same source preference, provider allowlist, download limits and
/// coalescing as the authenticated endpoint. Jobs contain no URLs or tokens.
pub(crate) async fn warm(pool: &PgPool, library: Uuid, id: Uuid) -> anyhow::Result<usize> {
    // One who may see the title, or nothing is found for it.
    let viewer: Option<Uuid> = sqlx::query_scalar(concat!(
        "SELECT a.account_id FROM entities e JOIN library_access a ON a.library_id=e.library_id
         JOIN accounts u ON u.id=a.account_id AND NOT u.disabled
         WHERE e.id=$1 AND e.library_id=$2 AND e.available",
        crate::rights::age_open!("e", "a.account_id"),
        "LIMIT 1"
    ))
    .bind(id)
    .bind(library)
    .fetch_optional(pool)
    .await?;
    let Some(viewer) = viewer else { return Ok(0) };
    let Some(item) = sources::Item::get(pool, id, viewer).await? else {
        return Ok(0);
    };
    let sizes: &[(Role, u32)] = match item.kind.as_str() {
        "episode" => &[(Role::Still, 640)],
        "artist" => &[
            (Role::Portrait, 320),
            (Role::Backdrop, 1280),
            (Role::Logo, 640),
        ],
        "album" | "book" | "audiobook" => &[(Role::Cover, 480)],
        "season" => &[(Role::Poster, 320)],
        "movie" | "tv" | "anime" => &[
            (Role::Poster, 320),
            (Role::Backdrop, 1280),
            (Role::Logo, 640),
        ],
        _ => return Ok(0),
    };
    let mut count = 0;
    let mut failed = false;
    for &(role, width) in sizes {
        if image_for(pool, &item, id, role, width, &mut false)
            .await?
            .is_some()
        {
            count += 1;
        } else if item.provider(role).is_some() {
            // A known source failed and no local fallback was available. Finish
            // the other roles first so a failed logo never blocks the poster.
            failed = true;
        }
    }
    anyhow::ensure!(!failed, "could not prepare provider artwork");
    Ok(count)
}

fn respond(
    bytes: Bytes,
    identity: &str,
    role: Role,
    version: Option<&str>,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(&bytes)));
    let immutable = version.is_some_and(|v| v == revision(role.name(), identity));
    let cache = if immutable {
        "private, max-age=604800, immutable"
    } else {
        "private, max-age=604800"
    };
    let builder = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::VARY, "Authorization")
        .header(header::CACHE_CONTROL, cache);
    let matches = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag);
    if matches {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .map_err(ApiError::unavailable);
    }
    builder
        .header(header::CONTENT_TYPE, "image/webp")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(bytes))
        .map_err(ApiError::unavailable)
}

fn encode(input: &[u8], role: Role, width: u32) -> Option<Bytes> {
    if vector::is_svg(input) {
        return compress(vector::draw(input, width)?, role, width);
    }
    let format = image::guess_format(input).ok()?;
    if !matches!(
        format,
        ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Ico
    ) {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 64_000_000 {
        return None;
    }
    compress(DynamicImage::from_decoder(decoder).ok()?, role, width)
}

/// Shrink a picture to the requested width and write it as WebP.
fn compress(mut image: DynamicImage, role: Role, width: u32) -> Option<Bytes> {
    let (w, h) = image.dimensions();
    let lossless = matches!(role, Role::Logo)
        || (image.has_alpha() && image.pixels().any(|(_, _, pixel)| pixel[3] < 255));
    if w > width {
        let height = ((u64::from(h) * u64::from(width) + u64::from(w) / 2) / u64::from(w)).max(1);
        image = image.resize_exact(width, height as u32, FilterType::Triangle);
    }
    if !lossless {
        let rgb = image.into_rgb8();
        let encoded = webp::Encoder::from_rgb(rgb.as_raw(), rgb.width(), rgb.height())
            .encode_simple(false, 82.0)
            .ok()?;
        return Some(Bytes::copy_from_slice(&encoded));
    }
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::WebP).ok()?;
    Some(output.into_inner().into())
}
