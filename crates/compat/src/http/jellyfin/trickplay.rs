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
    address,
    answer::{Answer, Refusal, id},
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
                    tracing::debug!(target: "heya::http::jellyfin::trickplay", "cannot read the seek-bar pictures of a title: {error:#}");
                }
                Err(_) => {
                    tracing::warn!(target: "heya::http::jellyfin::trickplay", "the storage does not answer about seek-bar pictures");
                    break;
                }
            }
        }
        item.trickplay = Some(found);
    }
}

/// The list of the sheets, for apps that do not count them by themselves. Its
/// addresses are signed, because a player asks for a sheet without a token.
async fn index(pool: &PgPool, opened: &Opened, width: u32) -> Answer<Response> {
    let read = async {
        let Some(sheets) = prepared::sheets_of(pool, opened.file).await? else {
            return Ok(None);
        };
        let height = sheets.height(&sheets.file(pool, 0).await?)?;
        anyhow::Ok(Some((sheets, height)))
    };
    let (sheets, height) = match read.await {
        Ok(Some(found)) => found,
        Ok(None) => return Err(Refusal::Missing),
        Err(error) => {
            tracing::warn!(target: "heya::http::jellyfin::trickplay", "cannot read the seek-bar pictures of a title: {error:#}");
            return Err(Refusal::Unavailable);
        }
    };
    let (own, columns, rows, interval, pictures) = sheets.shape();
    if own != width {
        return Err(Refusal::Missing);
    }
    let source = id(address::of(opened.caller.session, opened.file)?);
    let list = tiles((own, height), (columns, rows), interval, pictures, &source);
    Ok((
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        list,
    )
        .into_response())
}

fn tiles(
    (width, height): (u32, u32),
    (columns, rows): (u32, u32),
    interval: u32,
    pictures: u32,
    source: &str,
) -> String {
    let seconds = |pictures: u32| f64::from(pictures) * f64::from(interval) / 1000.0;
    let each = (columns * rows).max(1);
    let mut list = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{}\n#EXT-X-VERSION:7\n#EXT-X-MEDIA-SEQUENCE:1\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-IMAGES-ONLY\n",
        seconds(each.min(pictures)).ceil()
    );
    for number in 0..pictures.div_ceil(each) {
        let here = each.min(pictures - number * each);
        list += &format!(
            "#EXTINF:{},\n#EXT-X-TILES:RESOLUTION={width}x{height},LAYOUT={columns}x{rows},DURATION={}\n\
             {number}.jpg?MediaSourceId={source}\n",
            seconds(here),
            seconds(1)
        );
    }
    list + "#EXT-X-ENDLIST\n"
}

/// One sheet: `/Videos/{id}/Trickplay/320/0.jpg`.
pub(super) async fn sheet(
    opened: Opened,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Response> {
    let part = |name: &str| names.get(name).map(String::as_str).unwrap_or_default();
    let width: u32 = part("width").parse().map_err(|_| Refusal::Missing)?;
    if part("sheet") == "tiles.m3u8" {
        return index(&pool, &opened, width).await;
    }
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
            tracing::warn!(target: "heya::http::jellyfin::trickplay", "cannot read a sheet of seek-bar pictures: {error:#}");
            Err(Refusal::Unavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_names_each_sheet_and_the_last_one_is_shorter() {
        let list = tiles((320, 180), (10, 10), 10_000, 250, "ab");
        let sheets: Vec<_> = list.lines().filter(|line| !line.starts_with('#')).collect();
        let named = ["0", "1", "2"].map(|n| format!("{n}.jpg?MediaSourceId=ab"));
        assert_eq!(sheets, named);
        assert!(list.contains("#EXT-X-TARGETDURATION:1000\n"));
        assert!(list.contains(
            "#EXTINF:500,\n#EXT-X-TILES:RESOLUTION=320x180,LAYOUT=10x10,DURATION=10\n2.jpg"
        ));
    }
}
