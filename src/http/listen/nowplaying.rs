//! What a radio stream says it is playing, from the metadata between its audio
//! bytes. The audio is read only as far as the first title and is never passed
//! on.
use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{Json, extract::Query};
use reqwest::{Response, Url, header};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use super::{Result, Session, kept::Kept, net, stream_url};

/// The largest distance between two metadata blocks that is followed.
const MAX_INTERVAL: usize = 64 * 1024;
/// How much of a stream is read while its metadata blocks are empty.
const MAX_BYTES: usize = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(6);
static STREAMS: Semaphore = Semaphore::const_new(16);
static PLAYING: Kept<Option<NowPlaying>> = Kept::new(Duration::from_secs(10), 256);

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[schemars(rename = "RadioNowPlaying")]
pub(super) struct NowPlaying {
    artist: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct StreamQuery {
    /// The public address of the stream.
    url: String,
}

pub(super) async fn now_playing(
    _: Session,
    Query(query): Query<StreamQuery>,
) -> Result<Json<Option<NowPlaying>>> {
    let url = stream_url(&query.url)?;
    let playing: std::result::Result<Arc<_>, Infallible> = PLAYING
        .read(url.clone().as_str(), async || Ok(read(url).await))
        .await;
    let Ok(playing) = playing;
    Ok(Json((*playing).clone()))
}

/// Nothing when the stream gives no title, or cannot be read in time.
async fn read(url: Url) -> Option<NowPlaying> {
    let _slot = STREAMS.try_acquire().ok()?;
    tokio::time::timeout(TIMEOUT, async {
        let headers = [(header::HeaderName::from_static("icy-metadata"), "1")];
        let (_, response) = net::open_stream(url, &headers).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        first_title(response).await
    })
    .await
    .ok()?
}

async fn first_title(mut response: Response) -> Option<NowPlaying> {
    let interval: usize = response
        .headers()
        .get("icy-metaint")?
        .to_str()
        .ok()?
        .parse()
        .ok()
        .filter(|n| (1..=MAX_INTERVAL).contains(n))?;
    let mut data = Vec::new();
    // Where the next length byte is.
    let mut block = interval;
    loop {
        while let Some(&length) = data.get(block) {
            let end = block + 1 + usize::from(length) * 16;
            let Some(metadata) = data.get(block + 1..end) else {
                break;
            };
            if metadata.iter().any(|&b| b != 0) {
                return parse(metadata);
            }
            block = end + interval;
        }
        if data.len() > MAX_BYTES {
            return None;
        }
        data.extend_from_slice(&response.chunk().await.ok()??);
    }
}

fn parse(metadata: &[u8]) -> Option<NowPlaying> {
    // Older servers send Latin-1.
    let text = match std::str::from_utf8(metadata) {
        Ok(text) => text.to_owned(),
        Err(_) => metadata.iter().map(|&b| char::from(b)).collect(),
    };
    let text = text.trim_end_matches('\0');
    let value = text.split_once("StreamTitle='")?.1;
    // A title may hold an apostrophe, so only `';` ends it.
    let value = value
        .split_once("';")
        .map_or_else(|| value.strip_suffix('\'').unwrap_or(value), |(v, _)| v);
    let clean = |value: &str| {
        let mut value: String = value.chars().filter(|c| !c.is_control()).collect();
        value.truncate(value.floor_char_boundary(240));
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let (artist, title) = match value.split_once(" - ") {
        Some((artist, title)) => (clean(artist), clean(title)),
        None => (None, clean(value)),
    };
    (artist.is_some() || title.is_some()).then_some(NowPlaying { artist, title })
}
