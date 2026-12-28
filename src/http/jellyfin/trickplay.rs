//! The small pictures over the seek bar, in the sheets that Jellyfin's apps read.
//! Heya makes and finds them in the same form, so they are sent as they are.

use std::{collections::BTreeMap, time::Duration};

use axum::{
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sqlx::PgPool;
use tokio::time::timeout;

use super::{
    answer::{Answer, Refusal},
    item::Item,
    lists::Names,
    stream::Opened,
};
use crate::{http::prepared, library::trickplay::Sheets};

/// A title is shown without them when its storage does not answer.
const PATIENCE: Duration = Duration::from_secs(3);
/// Apps ask for the sheets of the titles that they name, one or a few.
pub(super) const MOST: usize = 10;

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Info {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    thumbnail_count: u32,
    interval: u32,
    bandwidth: u64,
}

/// By version, and then by the width of one picture.
pub(super) type Map = BTreeMap<String, BTreeMap<String, Info>>;

async fn info(pool: &PgPool, sheets: &Sheets) -> anyhow::Result<Info> {
    let (width, columns, rows, interval, pictures) = sheets.shape();
    let first = sheets.file(pool, 0).await?;
    Ok(Info {
        width,
        height: sheets.height(&first)?,
        tile_width: columns,
        tile_height: rows,
        thumbnail_count: pictures,
        interval,
        // Bits a second.
        bandwidth: first.len() as u64 * 8 * 1000
            / (u64::from(columns * rows) * u64::from(interval)).max(1),
    })
}

/// Say which sheets the versions of these films and episodes have.
pub(super) async fn add(pool: &PgPool, items: &mut [Item]) {
    for item in items {
        if item.media_type != "Video" || item.is_folder {
            continue;
        }
        let mut found = Map::new();
        for source in item.media_sources.iter().flatten() {
            let read = async {
                match prepared::sheets_of(pool, source.file).await? {
                    Some(sheets) => info(pool, &sheets).await.map(Some),
                    None => Ok(None),
                }
            };
            match timeout(PATIENCE, read).await {
                Ok(Ok(Some(info))) => {
                    let width = info.width.to_string();
                    found.insert(source.id.clone(), BTreeMap::from([(width, info)]));
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    tracing::debug!("cannot read the seek-bar pictures of a title: {error:#}");
                }
                Err(_) => {
                    tracing::warn!("the storage does not answer about seek-bar pictures");
                    break;
                }
            }
        }
        item.trickplay = Some(found);
    }
}

/// One sheet: `/Videos/{id}/Trickplay/320/0.jpg`.
pub(super) async fn sheet(
    opened: Opened,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Response> {
    let part = |name: &str| names.get(name).map(String::as_str).unwrap_or_default();
    let width: u32 = part("width").parse().map_err(|_| Refusal::Missing)?;
    let number: usize = part("sheet")
        .strip_suffix(".jpg")
        .and_then(|number| number.parse().ok())
        .ok_or(Refusal::Missing)?;
    let read = async {
        let Some(sheets) = prepared::sheets_of(&pool, opened.file).await? else {
            return Ok(None);
        };
        if sheets.shape().0 != width || number >= sheets.count() {
            return Ok(None);
        }
        sheets.file(&pool, number).await.map(Some)
    };
    let found: anyhow::Result<Option<Vec<u8>>> = read.await;
    match found {
        Ok(Some(bytes)) => Ok(([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response()),
        Ok(None) => Err(Refusal::Missing),
        Err(error) => {
            tracing::warn!("cannot read a sheet of seek-bar pictures: {error:#}");
            Err(Refusal::Unavailable)
        }
    }
}
