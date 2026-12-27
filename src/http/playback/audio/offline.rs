//! What a client needs to keep songs on its own disk: the file that playback
//! would choose, its version, size and levels. No playback session is made.
use super::*;
use crate::http::client::seen_items;
use futures_util::stream::{self, StreamExt};
use std::{collections::HashMap, time::Instant};

const MAX: usize = 20;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SongToPrepare {
    /// The song.
    item_id: Uuid,
    /// The file the listener chose for this song.
    file_id: Option<Uuid>,
    /// The song is kept to be played as part of its album.
    #[serde(default)]
    album: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PrepareSongs {
    /// At most 20 songs.
    items: Vec<SongToPrepare>,
    /// As for `POST /v1/play/audio`.
    profile: Profile,
}

#[derive(Serialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
enum SongStatus {
    Ready,
    /// A smaller copy is being made. Ask again.
    Preparing,
    #[default]
    Unavailable,
}

#[derive(Serialize, JsonSchema, Default)]
pub(super) struct PreparedSong {
    item_id: Uuid,
    status: SongStatus,
    /// Why the song is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<Uuid>,
    /// Changes when the bytes of the download change.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kbps: Option<u32>,
    /// Resolve against the server origin. Send the account token.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loudness: Option<loudness::Loudness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gapless: Option<loudness::Gapless>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audible: Option<Audible>,
    /// How the song begins and ends, where that is measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    edges: Option<crate::sonic::edges::Known>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PreparedSongs {
    items: Vec<PreparedSong>,
}

pub(super) async fn prepare_downloads(
    session: Session,
    State(pool): State<PgPool>,
    Json(mut req): Json<PrepareSongs>,
) -> Result<Json<PreparedSongs>> {
    if req.items.len() > MAX {
        return Err(bad("too_many_items"));
    }
    if !session.rights.permissions.may_download {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "download_not_allowed"));
    }
    let quality = req.profile.take_music_quality();
    let started = Instant::now();
    // What the account may see is read once for the whole list.
    let ids: Vec<_> = req.items.iter().map(|item| item.item_id).collect();
    let mut seen = HashMap::new();
    for item in seen_items(&pool, session.user, &ids).await? {
        seen.insert(item.id, item);
    }
    let mut songs = Vec::with_capacity(req.items.len());
    for (place, wanted) in req.items.iter().enumerate() {
        let mut item = seen.remove(&wanted.item_id);
        // A song that the list names twice.
        if item.is_none() && ids[..place].contains(&wanted.item_id) {
            item = seen_items(&pool, session.user, &[wanted.item_id])
                .await?
                .pop();
        }
        songs.push(plan_song(&pool, &session, item, wanted, &req.profile));
    }
    let seen_ms = started.elapsed().as_millis() as u64;
    // Four at a time, so that a long list never crowds out playback.
    let planned: Vec<_> = stream::iter(songs).buffered(4).collect().await;
    let planned_ms = started.elapsed().as_millis() as u64;
    let mut items = Vec::with_capacity(req.items.len());
    // Smaller copies are asked for in the order of the list.
    for (wanted, planned) in req.items.iter().zip(planned) {
        let found = match planned {
            Ok(planned) => download(&pool, &session, wanted, planned, &req.profile, quality).await,
            Err(error) => Err(error),
        };
        items.push(found.unwrap_or_else(|error| {
            let (status, problem) = error.into_problem();
            PreparedSong {
                item_id: wanted.item_id,
                status: if status == StatusCode::TOO_MANY_REQUESTS {
                    SongStatus::Preparing
                } else {
                    SongStatus::Unavailable
                },
                code: Some(problem.code),
                ..PreparedSong::default()
            }
        }));
    }
    tracing::info!(
        songs = items.len(),
        seen_ms,
        planned_ms,
        total_ms = started.elapsed().as_millis() as u64,
        "prepared songs to keep"
    );
    Ok(Json(PreparedSongs { items }))
}

/// What a song plays from, and what a player needs to know about it.
struct Planned {
    selection: Selection,
    candidate: Candidate,
    loudness: loudness::Loudness,
    gapless: loudness::Gapless,
    audible: Audible,
    edges: Option<crate::sonic::edges::Known>,
}

async fn plan_song(
    pool: &PgPool,
    session: &Session,
    item: Option<Item>,
    wanted: &SongToPrepare,
    profile: &Profile,
) -> Result<Planned> {
    let item = item.ok_or_else(hidden)?;
    if !item.is_track() {
        return Err(bad("not_a_track"));
    }
    let id = wanted.item_id;
    let mut order = Sequence::new("track", id, vec![id], None)?;
    order.chosen = wanted.file_id;
    let selection = Selection {
        id,
        item,
        order,
        chapter: None,
        only: None,
    };
    // The music limit is applied below, to the copy that is kept.
    let mut planning = session.clone();
    planning.rights.limits.max_music_kbps = None;
    let candidate = choose(pool, &planning, &selection, profile).await?;
    if candidate.plan.action != Action::Direct {
        return Err(bad("needs_conversion"));
    }
    let file_id = candidate.file_id;
    let stamp = candidate.source.file.stamp.clone();
    let stream = candidate.stream();
    let (mut loudness, gapless) = loudness::describe(&candidate.source.probe, stream, wanted.album);
    // A list of songs never waits and never measures. The client names its
    // songs through `/v1/songs/analyze`, in playing order, and asks again.
    if profile.bit_perfect {
        loudness.unity();
    } else {
        loudness
            .stored(pool, file_id, &stamp, &candidate.source.probe)
            .await?;
    }
    let duration_ms = candidate.plan.duration_ms;
    // Analysis reads the first audio stream. Its times do not fit another mix.
    let one_mix = candidate.source.probe["streams"]
        .as_array()
        .is_some_and(|s| s.iter().filter(|s| s["codec_type"] == "audio").count() == 1);
    let audible = if one_mix {
        let length = i64::try_from(duration_ms).unwrap_or_default();
        audible(pool, file_id, &stamp, length).await?
    } else {
        Audible::default()
    };
    let edges = if one_mix {
        crate::sonic::edges::known(pool, &[file_id])
            .await?
            .remove(&file_id)
    } else {
        None
    };
    Ok(Planned {
        selection,
        candidate,
        loudness,
        gapless,
        audible,
        edges,
    })
}

async fn download(
    pool: &PgPool,
    session: &Session,
    wanted: &SongToPrepare,
    planned: Planned,
    profile: &Profile,
    quality: Option<u32>,
) -> Result<PreparedSong> {
    let Planned {
        selection,
        candidate,
        loudness,
        mut gapless,
        audible,
        edges,
    } = planned;
    let file_id = candidate.file_id;
    let stamp = candidate.source.file.stamp.clone();
    let stream = candidate.stream();
    let duration_ms = candidate.plan.duration_ms;
    let mut download = PreparedSong {
        item_id: wanted.item_id,
        file_id: Some(file_id),
        duration_ms: Some(duration_ms),
        audible: Some(audible),
        edges,
        ..PreparedSong::default()
    };
    // Over the account's music limit, only a smaller copy may be kept.
    let (forced, quality) = rate_for(session, profile, &candidate, quality, profile.bit_perfect)?;
    let job = quality.and_then(|kbps| smaller_copy(&selection, &candidate, kbps));
    if forced && job.is_none() {
        return Err(super::super::refused("quality_not_allowed"));
    }
    if let Some(job) = job {
        if candidate.converted.is_some() && job.too_long(duration_ms) {
            return Err(bad("too_long_to_convert"));
        }
        let (stream, kbps) = (job.stream, job.kbps);
        download.kbps = Some(kbps);
        let Some(copy) = encoded::ready_or_start(pool, job).await? else {
            download.status = SongStatus::Preparing;
            return Ok(download);
        };
        gapless = loudness::Gapless::exact(copy.info.delay_samples, copy.info.padding_samples);
        download.version = Some(copy.version);
        download.size_bytes = Some(copy.size);
        download.url = Some(format!(
            "/v1/files/{file_id}/audio.m4a?stream={stream}&kbps={kbps}"
        ));
    } else {
        // The size that the scan read. Fetching the file checks that it is
        // still this version, so the folder is not asked here.
        let size: Option<i64> = sqlx::query_scalar(
            "SELECT size_bytes FROM library_files WHERE id=$1 AND content_stamp=$2",
        )
        .bind(file_id)
        .bind(&stamp)
        .fetch_optional(pool)
        .await?;
        let size = size
            .and_then(|size| u64::try_from(size).ok())
            .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "rescan_required"))?;
        download.kbps = plan::positive(&stream["bit_rate"]).map(|bits| bits / 1000);
        download.version = Some(files::version(file_id, &stamp));
        download.size_bytes = Some(size);
        download.url = Some(format!("/v1/files/{file_id}/content"));
    }
    download.status = SongStatus::Ready;
    download.loudness = Some(loudness);
    download.gapless = Some(gapless);
    Ok(download)
}
