//! Read the main colors of an item's artwork, which clients tint players with.
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::{
    sync::{Semaphore, mpsc},
    time::Instant,
};
use uuid::Uuid;

use super::super::{Session, artwork_of, hidden, protected};
use super::{ArtworkPath, Role, image_for, note_browsing, sources};
use crate::http::{ApiError, Problem};

/// The smallest preview width: enough pixels for its colors.
const SAMPLE_WIDTH: u32 = 96;
const MAX_COLORS: usize = 5;
/// Pictures in one request.
const MAX_ASKED: usize = 100;
/// How long a request for many pictures waits for colors that are not known.
const PATIENCE: Duration = Duration::from_secs(1);
/// Pictures whose colors are being found, for all requests together.
const MAX_RUNNING: usize = 400;
static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static MAKERS: Semaphore = Semaphore::const_new(4);
/// Colors closer than this (squared RGB distance) count as one.
const MIN_DISTANCE: u32 = 56 * 56;

/// The main colors of an artwork.
#[derive(Serialize, JsonSchema)]
pub struct ArtworkPalette {
    /// Up to five `#rrggbb` colors, the most prominent first. Colorful areas
    /// rank ahead of grey ones. Empty when the artwork has no clear color.
    colors: Vec<String>,
}

/// A picture whose colors are asked for.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskedPicture {
    id: Uuid,
    role: Role,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PalettesBody {
    /// At most 100 pictures.
    #[schemars(length(max = 100))]
    items: Vec<AskedPicture>,
}

/// The main colors of one of the pictures that were asked for.
#[derive(Clone, Default, Serialize, JsonSchema)]
struct KnownPalette {
    /// Up to five `#rrggbb` colors, the most prominent first. Empty when the
    /// picture has no clear color. Null without such a picture, or with `later`.
    colors: Option<Vec<String>>,
    /// The colors are not known yet. Ask again in a few seconds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    later: bool,
}

#[derive(Serialize, JsonSchema)]
struct Palettes {
    /// One entry for each picture, in the order of the request.
    palettes: Vec<KnownPalette>,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/items/{id}/artwork/{role}/palette",
            get_with(palette, |op| {
                protected(op)
                    .id("itemArtworkPalette")
                    .tag("Library")
                    .summary("Read the main colors of an artwork from a granted library")
                    .response::<200, Json<ArtworkPalette>>()
                    .response::<400, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/artwork/palettes",
            post_with(palettes, |op| {
                protected(op)
                    .id("artworkPalettes")
                    .tag("Library")
                    .summary("Read the main colors of many artworks")
                    .description(
                        "Answers within about a second. Colors that are not known by then have `later` set, and the server goes on to find them.",
                    )
                    .response::<200, Json<Palettes>>()
                    .response::<400, Json<Problem>>()
                    .response::<503, Json<Problem>>()
            }),
        )
}

async fn palette(
    session: Session,
    State(pool): State<PgPool>,
    Path(ArtworkPath { id, role }): Path<ArtworkPath>,
) -> Result<Json<ArtworkPalette>, ApiError> {
    let version = versions(&pool, session.user, &[id])
        .await?
        .remove(&(id, role.name()));
    if let Some(version) = &version
        && let Some(colors) = known(&pool, std::slice::from_ref(version))
            .await?
            .remove(version)
    {
        return Ok(Json(ArtworkPalette { colors }));
    }
    let item = sources::Item::get(&pool, id, session.user)
        .await?
        .ok_or_else(hidden)?;
    let (colors, sure) = read(&pool, &item, id, role)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    if let Some(version) = version.filter(|_| sure) {
        keep(&pool, &version, &colors).await?;
    }
    Ok(Json(ArtworkPalette { colors }))
}

async fn palettes(
    session: Session,
    State(pool): State<PgPool>,
    Json(body): Json<PalettesBody>,
) -> Result<Json<Palettes>, ApiError> {
    let end = Instant::now() + PATIENCE;
    if body.items.len() > MAX_ASKED {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "too_many_items"));
    }
    note_browsing();
    let ids: Vec<Uuid> = body.items.iter().map(|asked| asked.id).collect();
    // Only what the account may see has a version here.
    let versions = versions(&pool, session.user, &ids).await?;
    let version = |asked: &AskedPicture| versions.get(&(asked.id, asked.role.name()));
    let wanted: Vec<String> = body.items.iter().filter_map(version).cloned().collect();
    let mut found = known(&pool, &wanted).await?;
    let mut missing = Vec::new();
    for asked in &body.items {
        if let Some(version) = version(asked)
            && !found.contains_key(version)
            && begin(version)
        {
            missing.push((asked.id, asked.role, version.clone()));
        }
    }
    let mut made = make(pool, session.user, missing);
    let mut without = HashSet::new();
    while let Ok(Some((version, colors))) = tokio::time::timeout_at(end, made.recv()).await {
        match colors {
            Some(colors) => _ = found.insert(version, colors),
            None => _ = without.insert(version),
        }
    }
    let palettes = body
        .items
        .iter()
        .map(|asked| match version(asked) {
            None => KnownPalette::default(),
            Some(version) => {
                let colors = found.get(version).cloned();
                KnownPalette {
                    later: colors.is_none() && !without.contains(version),
                    colors,
                }
            }
        })
        .collect();
    Ok(Json(Palettes { palettes }))
}

/// The versions of the pictures that these items show now, by item and role.
async fn versions(
    pool: &PgPool,
    account: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<(Uuid, &'static str), String>> {
    const ROLES: [Role; 6] = [
        Role::Poster,
        Role::Backdrop,
        Role::Logo,
        Role::Still,
        Role::Cover,
        Role::Portrait,
    ];
    let mut versions = HashMap::new();
    for (id, addresses) in artwork_of(pool, account, ids).await? {
        for role in ROLES {
            let version = addresses
                .get(role.name())
                .and_then(|address| address.split_once('?'))
                .and_then(|(_, query)| query.split('&').find_map(|part| part.strip_prefix("v=")));
            if let Some(version) = version {
                versions.insert((id, role.name()), version.to_owned());
            }
        }
    }
    Ok(versions)
}

async fn known(pool: &PgPool, versions: &[String]) -> sqlx::Result<HashMap<String, Vec<String>>> {
    Ok(
        sqlx::query_as("SELECT version,colors FROM artwork_colors WHERE version=ANY($1)")
            .bind(versions)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect(),
    )
}

async fn keep(pool: &PgPool, version: &str, colors: &[String]) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO artwork_colors(version,colors) VALUES ($1,$2) ON CONFLICT DO NOTHING")
        .bind(version)
        .bind(colors)
        .execute(pool)
        .await?;
    Ok(())
}

/// The colors of a picture, and whether it is the one that the item shows and
/// not a stand-in for one that cannot be read now.
async fn read(
    pool: &PgPool,
    item: &sources::Item,
    id: Uuid,
    role: Role,
) -> sqlx::Result<Option<(Vec<String>, bool)>> {
    let mut stale = false;
    let Some((bytes, _)) = image_for(pool, item, id, role, SAMPLE_WIDTH, &mut stale).await? else {
        return Ok(None);
    };
    let colors = colors(&bytes)
        .into_iter()
        .map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}"))
        .collect();
    Ok(Some((colors, !stale)))
}

/// Whether the item has no such picture, and not only one that cannot be read
/// now. A provider's picture can always come later.
async fn without_picture(
    pool: &PgPool,
    item: &sources::Item,
    id: Uuid,
    role: Role,
) -> sqlx::Result<bool> {
    if item.provider(role).is_some() {
        return Ok(false);
    }
    for source in item.local_sources(pool, id, role).await? {
        if !source.opens(pool).await {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Note that the colors of this version are being found. False when they are
/// already, or when enough others wait.
fn begin(version: &str) -> bool {
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    running.len() < MAX_RUNNING && running.insert(version.to_owned())
}

/// Ends the note of `begin`, also when the work stops early.
struct Running(String);

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Find and keep the colors of these pictures. A result without colors is a
/// picture that does not exist. That is not kept, because one can come under
/// the same version. The work goes on when nobody waits for the results.
fn make(
    pool: PgPool,
    account: Uuid,
    missing: Vec<(Uuid, Role, String)>,
) -> mpsc::Receiver<(String, Option<Vec<String>>)> {
    let (done, results) = mpsc::channel(MAX_ASKED);
    for (id, role, version) in missing {
        let (pool, done) = (pool.clone(), done.clone());
        let running = Running(version);
        tokio::spawn(async move {
            let version = &running.0;
            let Ok(_slot) = MAKERS.acquire().await else {
                return;
            };
            let work = async {
                let Some(item) = sources::Item::get(&pool, id, account).await? else {
                    return Ok(None);
                };
                match read(&pool, &item, id, role).await? {
                    Some((colors, true)) => {
                        keep(&pool, version, &colors).await?;
                        Ok::<_, sqlx::Error>(Some(Some(colors)))
                    }
                    Some((_, false)) => Ok(None),
                    None => Ok(without_picture(&pool, &item, id, role)
                        .await?
                        .then_some(None)),
                }
            };
            match work.await {
                Ok(Some(colors)) => _ = done.send((version.clone(), colors)).await,
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not keep the colors of a picture"),
            }
        });
    }
    results
}

/// Group the pixels by color (4 bits a channel) and rank the groups by size,
/// weighted toward colorful and bright ones. Near repeats are left out.
fn colors(input: &[u8]) -> Vec<[u8; 3]> {
    let Ok(image) = image::load_from_memory(input) else {
        return Vec::new();
    };
    let mut groups = vec![(0u32, [0u32; 3]); 4096];
    for pixel in image.into_rgb8().pixels() {
        let [r, g, b] = pixel.0;
        let key = (usize::from(r >> 4) << 8) | (usize::from(g >> 4) << 4) | usize::from(b >> 4);
        let (count, sum) = &mut groups[key];
        *count += 1;
        sum[0] += u32::from(r);
        sum[1] += u32::from(g);
        sum[2] += u32::from(b);
    }
    let mut ranked: Vec<([u8; 3], f32)> = groups
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, sum)| {
            let color = sum.map(|channel| (channel / count) as u8);
            let max = f32::from(*color.iter().max().unwrap_or(&0)) / 255.0;
            let min = f32::from(*color.iter().min().unwrap_or(&0)) / 255.0;
            let score = count as f32 * (0.12 + (max - min)) * (0.15 + max);
            (color, score)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut picked: Vec<[u8; 3]> = Vec::new();
    for (color, _) in ranked {
        if picked
            .iter()
            .all(|other| distance(*other, color) >= MIN_DISTANCE)
        {
            picked.push(color);
            if picked.len() == MAX_COLORS {
                break;
            }
        }
    }
    picked
}

fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(y)).pow(2))
        .sum()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgb, RgbImage};

    use super::colors;

    fn png(image: &RgbImage) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn colorful_areas_rank_ahead_of_larger_grey_ones() {
        // Half dark grey, a third deep blue, the rest orange.
        let image = RgbImage::from_fn(60, 60, |x, _| match x {
            0..30 => Rgb([40, 40, 44]),
            30..50 => Rgb([30, 60, 200]),
            _ => Rgb([240, 140, 30]),
        });
        let found = colors(&png(&image));
        assert_eq!(found.len(), 3);
        assert_eq!(found[0], [30, 60, 200]);
        assert_eq!(found[1], [240, 140, 30]);
        assert_eq!(found[2], [40, 40, 44]);
    }

    #[test]
    fn near_repeats_count_once_and_bad_input_has_none() {
        let image = RgbImage::from_fn(20, 20, |x, _| {
            if x % 2 == 0 {
                Rgb([200, 20, 20])
            } else {
                Rgb([210, 30, 25])
            }
        });
        assert_eq!(colors(&png(&image)).len(), 1);
        assert!(colors(b"not an image").is_empty());
    }
}
