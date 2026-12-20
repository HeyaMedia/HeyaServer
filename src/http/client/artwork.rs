//! Serve small authenticated previews from the local inventory and metadata snapshots.
mod cache;
mod embedded;
#[macro_use]
mod library;
mod provider;
mod sources;

pub(crate) use library::sweep;

use std::{io::Cursor, sync::LazyLock};

use aide::{
    axum::{ApiRouter, routing::get_with},
    openapi::MediaType,
};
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
use crate::http::{ApiError, Problem};

const MAX_SOURCE_BYTES: usize = 20_000_000;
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
            Self::Backdrop => 1280,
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
struct PreviewQuery {
    /// Requested width in pixels. The server selects the nearest preview size.
    w: Option<u32>,
    /// Source revision from the browse response.
    v: Option<String>,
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

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/items/{id}/artwork/{role}",
        get_with(preview, |op| {
            protected(op)
                .id("itemArtwork")
                .tag("Library")
                .summary("Read a sized artwork preview from a granted library")
                .response_with::<200, Bytes, _>(|mut r| {
                    r.inner().content.clear();
                    r.inner()
                        .content
                        .insert("image/webp".into(), MediaType::default());
                    r.description("Sized WebP image")
                })
                .response_with::<304, (), _>(|r| r.description("The preview matches If-None-Match"))
                .response::<400, Json<Problem>>()
        }),
    )
}

async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Path(ArtworkPath { id, role }): Path<ArtworkPath>,
    Query(query): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let item = sources::Item::get(&pool, id, session.user)
        .await?
        .ok_or_else(hidden)?;
    let place = item.place(role).ok_or_else(hidden)?;
    if let Some(identity) = item.provider(role)
        && let Some(bytes) = cache::get_or_render(&place, &identity, role, width, || {
            provider::original(&identity, role, width)
        })
        .await
    {
        return respond(bytes, &identity, role, query.v.as_deref(), &headers);
    }
    for source in item.local_sources(&pool, id, role).await? {
        let identity = source.identity();
        let render = || source.original(role, width);
        if let Some(bytes) = cache::get_or_render(&place, &identity, role, width, render).await {
            return respond(bytes, &identity, role, query.v.as_deref(), &headers);
        }
    }
    Err(ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))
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
    let format = image::guess_format(input).ok()?;
    if !matches!(
        format,
        ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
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
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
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
