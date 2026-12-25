//! What a client needs to keep songs on its own disk: the file that playback
//! would choose, its version, size and levels. No playback session is made.
use super::*;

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
    let mut items = Vec::with_capacity(req.items.len());
    // One song at a time, so that a long list never crowds out playback.
    for item in &req.items {
        let found = download(&pool, &session, item, &req.profile, quality).await;
        items.push(found.unwrap_or_else(|error| {
            let (status, problem) = error.into_problem();
            PreparedSong {
                item_id: item.item_id,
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
    Ok(Json(PreparedSongs { items }))
}

async fn download(
    pool: &PgPool,
    session: &Session,
    wanted: &SongToPrepare,
    profile: &Profile,
    quality: Option<u32>,
) -> Result<PreparedSong> {
    let order = AudioOrderRequest {
        item: wanted.item_id,
        member: None,
        intent: AudioIntent::Start,
        context: None,
        repeat: Repeat::Off,
    };
    let mut selection = select(pool, session.user, &order).await?;
    if selection.id != wanted.item_id || !selection.item.is_track() {
        return Err(bad("not_a_track"));
    }
    selection.order.chosen = wanted.file_id;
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
    let (mut loudness, mut gapless) =
        loudness::describe(&candidate.source.probe, stream, wanted.album);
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
    let mut download = PreparedSong {
        item_id: wanted.item_id,
        file_id: Some(file_id),
        duration_ms: Some(duration_ms),
        audible: Some(audible),
        ..PreparedSong::default()
    };
    // Over the account's music limit, only a smaller copy may be kept.
    let limits = session.rights.limits;
    let forced = !limits.allows_original(&candidate.source.probe);
    let quality = if forced {
        let most = limits
            .music_copy()
            .filter(|_| !profile.bit_perfect)
            .ok_or_else(|| super::super::refused("quality_not_allowed"))?;
        Some(quality.map_or(most, |asked| asked.min(most)))
    } else {
        quality
    };
    let job = quality.and_then(|kbps| smaller_copy(&selection, &candidate, kbps));
    if forced && job.is_none() {
        return Err(super::super::refused("quality_not_allowed"));
    }
    if let Some(job) = job {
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
        let size = files::open(pool, &candidate.source.file).await?.size();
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
