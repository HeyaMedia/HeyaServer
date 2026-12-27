//! Controls for video conversion, the video cache, preview pictures, music
//! analysis and online markers. Settings apply to this process at once and to
//! others within a few seconds.
use super::*;
use crate::http::prepared::{self, LimitSource, Removed};
use crate::http::{client, discovery, server};
use crate::{
    accelerator::{self, Device, Engine},
    jobs::{media, settings},
    keys::{Key, Scope},
    library::markers::{Coverage, coverage, online},
    sonic,
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/markers",
            get_with(markers, |op| {
                admin(op, "adminMarkers")
                    .summary("Read whether intro and credits times are looked up online, and how many videos have some")
                    .response::<200, Json<SkipMarkers>>()
            })
            .put_with(set_markers, |op| {
                admin(op, "adminSetMarkers")
                    .summary("Turn online lookups of intro and credits times on or off")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/lyrics",
            get_with(lyrics, |op| {
                admin(op, "adminLyrics")
                    .summary("Read which services are asked for lyrics")
                    .response::<200, Json<Lyrics>>()
            })
            .put_with(set_lyrics, |op| {
                admin(op, "adminSetLyrics")
                    .summary("Choose the services for lyrics and what comes first")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/age-ratings",
            get_with(age_ratings, |op| {
                admin(op, "adminAgeRatings")
                    .summary("Read the country of the shown age ratings")
                    .response::<200, Json<AgeRatings>>()
            })
            .put_with(set_age_ratings, |op| {
                let op = admin(op, "adminSetAgeRatings")
                    .summary("Choose the country of the shown age ratings")
                    .response::<204, ()>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/admin/discovery",
            get_with(announcement, |op| {
                admin(op, "adminDiscovery")
                    .summary("Read whether apps find the server on the local network")
                    .response::<200, Json<NetworkAnnouncement>>()
            })
            .put_with(set_announcement, |op| {
                admin(op, "adminSetDiscovery")
                    .summary("Turn the local network announcement on or off")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/video-cache",
            get_with(video_cache, |op| {
                admin(op, "adminVideoCache")
                    .summary("Read the size and limit of the video cache")
                    .response::<200, Json<VideoCache>>()
            })
            .put_with(set_video_cache, |op| {
                admin(op, "adminSetVideoCache")
                    .summary("Set or reset the video cache limit")
                    .response::<200, Json<VideoCacheChange>>()
            })
            .delete_with(clear_video_cache, |op| {
                admin(op, "adminClearVideoCache")
                    .summary("Remove cached video files that no playback session uses")
                    .response::<200, Json<Removed>>()
            }),
        )
        .api_route(
            "/v1/admin/conversions",
            get_with(conversions, |op| {
                admin(op, "adminConversions")
                    .summary("Read how video is converted and the detected engines")
                    .response::<200, Json<Conversions>>()
            })
            .patch_with(set_conversions, |op| {
                admin(op, "adminSetConversions")
                    .summary("Change the video job limit or the preferred engine")
                    .response::<200, Json<Conversions>>()
            }),
        )
        .api_route(
            "/v1/admin/workers",
            get_with(job_workers, |op| {
                admin(op, "adminWorkers")
                    .summary("Read the number of workers of each job queue")
                    .response::<200, Json<Vec<QueueWorkers>>>()
            })
            .patch_with(set_job_workers, |op| {
                admin(op, "adminSetWorkers")
                    .summary("Change the number of workers of job queues")
                    .response::<200, Json<Vec<QueueWorkers>>>()
            }),
        )
        .api_route(
            "/v1/admin/runtime-limits",
            get_with(runtime_limits, |op| {
                admin(op, "adminRuntimeLimits")
                    .summary("Read how long one run of each background task may take")
                    .response::<200, Json<Vec<RuntimeLimit>>>()
            })
            .patch_with(set_runtime_limits, |op| {
                let op = admin(op, "adminSetRuntimeLimits")
                    .summary("Change how long background tasks may take")
                    .response::<200, Json<Vec<RuntimeLimit>>>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/admin/previews",
            get_with(previews, |op| {
                admin(op, "adminPreviews")
                    .summary("Count the videos with trickplay pictures in each library")
                    .response::<200, Json<Previews>>()
            })
            .put_with(set_previews, |op| {
                admin(op, "adminSetPreviews")
                    .summary("Choose when trickplay pictures are made")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/previews",
            post_with(queue_previews, |op| {
                let op = admin(op, "adminQueuePreviews")
                    .summary("Make the missing trickplay pictures of a video library");
                let op = errors::<400>(op, &["video_library_required"]);
                errors::<404>(op, &["not_found"]).response::<202, Json<media::QueuedPreviews>>()
            }),
        )
        .api_route(
            "/v1/admin/music-analysis",
            get_with(music_analysis, |op| {
                admin(op, "adminMusicAnalysis")
                    .summary("Read analysis models, concurrency and text search coverage")
                    .response::<200, Json<MusicAnalysis>>()
            })
            .put_with(set_music_analysis, |op| {
                admin(op, "adminSetMusicAnalysis")
                    .summary("Change how many tracks are analyzed at once")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/music-analysis/models",
            post_with(download_models, |op| {
                admin(op, "adminDownloadModels")
                    .summary("Download the missing analysis models in the background")
                    .response::<202, Json<ModelDownload>>()
            }),
        )
}

async fn load(pool: &PgPool) -> Result<settings::Settings> {
    settings::load(pool).await.map_err(ApiError::unavailable)
}

/// Reject a value before anything changes.
fn check(name: &str, value: &str) -> Result<()> {
    Key::lookup(Scope::Server, name)
        .and_then(|key| key.parse(value).map(|_| ()))
        .map_err(|_| invalid())
}

/// Store the settings and record them, then apply them to this process.
pub(super) async fn save(
    pool: &PgPool,
    actor: &Admin,
    action: &'static str,
    values: &[(&str, Option<String>)],
) -> Result<()> {
    for (name, value) in values {
        if let Some(value) = value {
            check(name, value)?;
        }
    }
    let mut tx = pool.begin().await?;
    for (name, value) in values {
        settings::store(&mut tx, name, value.as_deref())
            .await
            .map_err(ApiError::unavailable)?;
        let value = value.as_deref().unwrap_or("default");
        audit(&mut tx, actor, action, format!("{name}={value}")).await?;
    }
    tx.commit().await?;
    settings::apply(pool).await.map_err(ApiError::unavailable)?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OnlineMarkers {
    /// Ask TheIntroDB and AniSkip for the times when a movie or episode plays,
    /// and before a library makes markers itself. They see the titles, in time
    /// those of the whole library, and this server's address. On for a new server.
    online_markers: bool,
}

#[derive(Serialize, JsonSchema)]
struct SkipMarkers {
    /// Whether online services are asked.
    online_markers: bool,
    /// The movie, TV and anime libraries.
    libraries: Vec<Coverage>,
}

async fn markers(_: Admin, State(pool): State<PgPool>) -> Result<Json<SkipMarkers>> {
    let (online_markers, libraries) = tokio::try_join!(online::enabled(&pool), coverage(&pool))?;
    Ok(Json(SkipMarkers {
        online_markers,
        libraries,
    }))
}

async fn set_markers(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<OnlineMarkers>,
) -> Result<StatusCode> {
    save(
        &pool,
        &actor,
        "markers.configured",
        &[(online::SETTING, Some(data.online_markers.to_string()))],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "LyricsSettings")]
struct Lyrics {
    /// The services to ask, the preferred one first: `unison` and `lrclib`.
    /// Those that are left out are not asked, and what they gave stays hidden.
    /// A service learns the artist, title, album, length and ISRC of a song.
    sources: Vec<String>,
    /// Lyrics with a time for each word come before a song's own ones that
    /// have none. Then the services are also asked for songs with own lyrics.
    words_first: bool,
}

async fn lyrics(_: Admin, State(pool): State<PgPool>) -> Result<Json<Lyrics>> {
    let sources = client::lyrics_services(&pool).await?;
    Ok(Json(Lyrics {
        sources: sources.into_iter().map(str::to_owned).collect(),
        words_first: client::lyrics_words_first(&pool).await?,
    }))
}

async fn set_lyrics(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<Lyrics>,
) -> Result<StatusCode> {
    let known = |name: &String| client::LYRICS_SERVICES.contains(&name.as_str());
    let twice = data
        .sources
        .iter()
        .enumerate()
        .any(|(at, name)| data.sources[..at].contains(name));
    if twice || !data.sources.iter().all(known) {
        return Err(invalid());
    }
    let sources = match data.sources.as_slice() {
        [] => "none".to_owned(),
        sources => sources.join(","),
    };
    save(
        &pool,
        &actor,
        "lyrics.configured",
        &[
            (client::LYRICS_SETTING, Some(sources)),
            (
                client::LYRICS_WORDS_FIRST,
                Some(data.words_first.to_string()),
            ),
        ],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AgeRatings {
    /// ISO 3166-1 alpha-2 code. A title without a rating of this country
    /// shows its US rating.
    country: String,
}

async fn age_ratings(_: Admin, State(pool): State<PgPool>) -> Result<Json<AgeRatings>> {
    let country = sqlx::query_scalar(
        "SELECT value FROM config WHERE account_id IS NULL AND key='rating_country'",
    )
    .fetch_optional(&pool)
    .await?
    .unwrap_or_else(|| "US".to_owned());
    Ok(Json(AgeRatings { country }))
}

async fn set_age_ratings(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<AgeRatings>,
) -> Result<StatusCode> {
    if !crate::metadata::rating_country(&data.country) {
        return Err(invalid());
    }
    save(
        &pool,
        &actor,
        "age_ratings.configured",
        &[(crate::metadata::RATING_COUNTRY, Some(data.country))],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
struct NetworkAnnouncement {
    /// Off by default.
    enabled: bool,
    /// False while off, and on a server that only its own computer reaches.
    announcing: bool,
    /// Why it is not announced, when it is on.
    state: discovery::HomeSearch,
    /// Whether the search of Jellyfin apps gets an answer. That is on while the
    /// apps may use the server.
    jellyfin: discovery::HomeSearch,
    /// The server runs in a container, whose network may keep the search of the
    /// home network out.
    contained: bool,
    /// The name that clients see.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NetworkAnnouncementChange {
    enabled: bool,
}

async fn announcement(_: Admin, State(pool): State<PgPool>) -> Result<Json<NetworkAnnouncement>> {
    let now = discovery::state();
    Ok(Json(NetworkAnnouncement {
        enabled: discovery::enabled(&pool).await?,
        announcing: now.heya == discovery::HomeSearch::On,
        state: now.heya,
        jellyfin: now.jellyfin,
        contained: server::contained(),
        name: discovery::name(),
    }))
}

async fn set_announcement(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<NetworkAnnouncementChange>,
) -> Result<StatusCode> {
    save(
        &pool,
        &actor,
        "discovery.configured",
        &[(discovery::SETTING, Some(data.enabled.to_string()))],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
struct VideoCache {
    size_bytes: u64,
    files: u64,
    limit_bytes: u64,
    limit_source: LimitSource,
}

async fn cache_report() -> Result<VideoCache> {
    let (size_bytes, files) = prepared::cache_usage()
        .await
        .map_err(ApiError::unavailable)?;
    let (limit_bytes, limit_source) = prepared::cache_limit();
    Ok(VideoCache {
        size_bytes,
        files,
        limit_bytes,
        limit_source,
    })
}

async fn video_cache(_: Admin, State(pool): State<PgPool>) -> Result<Json<VideoCache>> {
    settings::apply(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(cache_report().await?))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetVideoCache {
    /// From 64 MiB to 16 TiB. Null returns to the environment or default.
    limit_bytes: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
struct VideoCacheChange {
    /// Files removed to fit the new limit.
    removed: Removed,
    cache: VideoCache,
}

async fn set_video_cache(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetVideoCache>,
) -> Result<Json<VideoCacheChange>> {
    let value = data.limit_bytes.map(|bytes| bytes.to_string());
    save(
        &pool,
        &actor,
        "video_cache.configured",
        &[(settings::VIDEO_CACHE_BYTES, value)],
    )
    .await?;
    let removed = prepared::trim_cache(&pool, prepared::cache_limit().0)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(VideoCacheChange {
        removed,
        cache: cache_report().await?,
    }))
}

async fn clear_video_cache(actor: Admin, State(pool): State<PgPool>) -> Result<Json<Removed>> {
    let removed = prepared::trim_cache(&pool, 0)
        .await
        .map_err(ApiError::unavailable)?;
    let mut conn = pool.acquire().await?;
    let subject = format!("files={}", removed.removed_files);
    audit(&mut conn, &actor, "video_cache.cleared", subject).await?;
    Ok(Json(removed))
}

#[derive(Serialize, JsonSchema)]
struct Conversions {
    /// Video jobs that may run at once, from 1 to 16.
    video_jobs: usize,
    /// Video jobs that this process runs now.
    active_jobs: i32,
    /// `auto`, `software` or the ID of a detected engine.
    engine: String,
    /// Detected hardware engines.
    engines: Vec<Device>,
}

async fn engines() -> Vec<Device> {
    let mut devices = accelerator::devices().await;
    devices.retain(|device| device.engine != Engine::Software);
    devices
}

async fn conversions(_: Admin, State(pool): State<PgPool>) -> Result<Json<Conversions>> {
    let stored = load(&pool).await?;
    Ok(Json(Conversions {
        video_jobs: stored.video_jobs,
        active_jobs: accelerator::active_jobs(),
        engine: stored.video_engine,
        engines: engines().await,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetConversions {
    video_jobs: Option<u64>,
    engine: Option<String>,
}

async fn set_conversions(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetConversions>,
) -> Result<Json<Conversions>> {
    let mut values = Vec::new();
    if let Some(jobs) = data.video_jobs {
        values.push((settings::VIDEO_JOBS, Some(jobs.to_string())));
    }
    if let Some(engine) = data.engine {
        if engine != accelerator::AUTO
            && engine != accelerator::SOFTWARE
            && !engines().await.iter().any(|device| device.id == engine)
        {
            return Err(invalid());
        }
        values.push((settings::VIDEO_ENGINE, Some(engine)));
    }
    if values.is_empty() {
        return Err(invalid());
    }
    save(&pool, &actor, "conversions.configured", &values).await?;
    conversions(actor, State(pool)).await
}

/// Music analysis has its own setting, `/v1/admin/music-analysis`.
#[derive(Serialize, JsonSchema)]
struct QueueWorkers {
    queue: &'static str,
    /// Jobs of this queue that each worker process runs at once.
    workers: usize,
    default: usize,
    max: usize,
}

async fn job_workers(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<QueueWorkers>>> {
    let stored = load(&pool).await?;
    Ok(Json(
        settings::QUEUES
            .iter()
            .zip(stored.workers)
            .map(|(queue, workers)| QueueWorkers {
                queue: queue.name,
                workers,
                default: queue.default,
                max: queue.max,
            })
            .collect(),
    ))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetWorkers {
    /// Queue names with their new number of workers. Null returns to the
    /// default, and queues that are not named keep their number.
    queues: std::collections::BTreeMap<String, Option<u64>>,
}

async fn set_job_workers(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetWorkers>,
) -> Result<Json<Vec<QueueWorkers>>> {
    let values = data
        .queues
        .into_iter()
        .map(|(name, workers)| {
            let queue = settings::QUEUES
                .iter()
                .find(|queue| queue.name == name)
                .ok_or_else(invalid)?;
            Ok((queue.key, workers.map(|workers| workers.to_string())))
        })
        .collect::<Result<Vec<_>>>()?;
    if values.is_empty() {
        return Err(invalid());
    }
    save(&pool, &actor, "workers.configured", &values).await?;
    job_workers(actor, State(pool)).await
}

#[derive(Serialize, JsonSchema)]
struct RuntimeLimit {
    /// A job kind, or `cleanup` or `vacuum`.
    kind: &'static str,
    /// The longest one run may take. Null has no limit.
    seconds: Option<u64>,
    default_seconds: Option<u64>,
}

async fn runtime_limits(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<RuntimeLimit>>> {
    let stored = load(&pool).await?;
    Ok(Json(
        settings::LIMITS
            .iter()
            .zip(stored.limits)
            .map(|(limit, seconds)| RuntimeLimit {
                kind: limit.kind,
                seconds: seconds.or(limit.default),
                default_seconds: limit.default,
            })
            .collect(),
    ))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetRuntimeLimits {
    /// Kinds with their new limit in seconds, from 10 to 604800. Null returns
    /// to the default, and kinds that are not named keep their limit.
    limits: std::collections::BTreeMap<String, Option<u64>>,
}

async fn set_runtime_limits(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetRuntimeLimits>,
) -> Result<Json<Vec<RuntimeLimit>>> {
    let values = data
        .limits
        .into_iter()
        .map(|(kind, seconds)| {
            let limit = settings::LIMITS
                .iter()
                .find(|limit| limit.kind == kind)
                .ok_or_else(invalid)?;
            Ok((limit.key, seconds.map(|seconds| seconds.to_string())))
        })
        .collect::<Result<Vec<_>>>()?;
    if values.is_empty() {
        return Err(invalid());
    }
    save(&pool, &actor, "workers.configured", &values).await?;
    runtime_limits(actor, State(pool)).await
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Generation {
    /// When somebody plays the video, or an administrator asks.
    OnDemand,
    /// Every video library in the background.
    All,
}

#[derive(Serialize, JsonSchema)]
struct LibraryPreviews {
    library_id: Uuid,
    name: String,
    kind: String,
    /// Files that can have trickplay pictures: `beside`, `made` and `missing`.
    eligible: u64,
    /// Files with pictures: `beside` and `made`.
    ready: u64,
    /// Files with pictures beside the video.
    beside: u64,
    /// Files whose pictures Heya made and keeps in its own folder.
    made: u64,
    /// Files without pictures, also when those beside the video do not fit it.
    /// A request to queue takes exactly these.
    missing: u64,
    /// Files whose pictures were made and then dropped by the cache. They are
    /// made again when the file is played or an administrator asks.
    dropped: u64,
    /// Files that are at fault themselves, so no pictures can be made.
    failed: u64,
    /// Files that are not looked at yet, after a start or a change. They are in
    /// none of the other numbers.
    uncounted: u64,
}

#[derive(Serialize, JsonSchema)]
struct Previews {
    generation: Generation,
    libraries: Vec<LibraryPreviews>,
}

async fn previews(_: Admin, State(pool): State<PgPool>) -> Result<Json<Previews>> {
    let generation = if load(&pool).await?.prepare_all {
        Generation::All
    } else {
        Generation::OnDemand
    };
    let found: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id,name,kind FROM libraries
         WHERE removed_at IS NULL AND kind IN ('movies','tv','anime') ORDER BY name",
    )
    .fetch_all(&pool)
    .await?;
    // Name a few batches here and leave the rest to the worker, so that the
    // page does not wait for them all.
    media::name_some_previews(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let ids: Vec<_> = found.iter().map(|(id, ..)| *id).collect();
    let mut counted = media::previews(&pool, &ids)
        .await
        .map_err(ApiError::unavailable)?;
    let libraries = found
        .into_iter()
        .map(|(library_id, name, kind)| {
            let coverage = counted.remove(&library_id).unwrap_or_default();
            let ready = coverage.beside + coverage.made;
            LibraryPreviews {
                library_id,
                name,
                kind,
                eligible: coverage.eligible,
                ready,
                beside: coverage.beside,
                made: coverage.made,
                missing: coverage.eligible - ready,
                dropped: coverage.dropped,
                failed: coverage.failed,
                uncounted: coverage.uncounted,
            }
        })
        .collect();
    Ok(Json(Previews {
        generation,
        libraries,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetPreviews {
    generation: Generation,
}

async fn set_previews(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetPreviews>,
) -> Result<StatusCode> {
    let value = match data.generation {
        Generation::OnDemand => "on_demand",
        Generation::All => "all",
    };
    save(
        &pool,
        &actor,
        "previews.configured",
        &[(settings::VIDEO_PREPARE, Some(value.into()))],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn queue_previews(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<media::QueuedPreviews>)> {
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM libraries WHERE id=$1 AND removed_at IS NULL")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    if !matches!(kind.as_str(), "movies" | "tv" | "anime") {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "video_library_required",
        ));
    }
    let queued = media::queue_previews(&pool, id)
        .await
        .map_err(ApiError::unavailable)?;
    let mut conn = pool.acquire().await?;
    audit(&mut conn, &actor, "previews.queued", id).await?;
    Ok((StatusCode::ACCEPTED, Json(queued)))
}

#[derive(Serialize, JsonSchema)]
struct MusicAnalysis {
    /// Tracks analyzed at once by each worker, from 1 to `most_tracks_at_once`.
    tracks_at_once: usize,
    /// Without a setting: one for each processor core.
    default_tracks_at_once: usize,
    most_tracks_at_once: usize,
    /// Memory that these tracks may hold together, in GB. No new track begins
    /// when either limit is reached.
    memory_gb: u64,
    /// Without a setting: a quarter of the memory that was free, up to 4 GB.
    default_memory_gb: u64,
    models: Vec<sonic::Model>,
    libraries: Vec<sonic::TextCoverage>,
    /// The beats and the tempo of all music, which follow the analysis.
    beats: sonic::ends::Progress,
}

async fn music_analysis(_: Admin, State(pool): State<PgPool>) -> Result<Json<MusicAnalysis>> {
    let engine = load(&pool).await?;
    let default_memory_gb = sonic::room::default_gb();
    let models = sonic::inventory().await.map_err(ApiError::unavailable)?;
    let finder = models.iter().any(sonic::Model::finds_beats);
    Ok(Json(MusicAnalysis {
        tracks_at_once: engine.sonic_tracks,
        default_tracks_at_once: settings::default_sonic_tracks(),
        most_tracks_at_once: settings::MOST_SONIC_TRACKS,
        memory_gb: engine.sonic_memory_gb.unwrap_or(default_memory_gb),
        default_memory_gb,
        models,
        libraries: sonic::text_coverage(&pool)
            .await
            .map_err(ApiError::unavailable)?,
        beats: sonic::ends::progress(&pool, finder)
            .await
            .map_err(ApiError::unavailable)?,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetMusicAnalysis {
    /// Absent leaves it as it is.
    tracks_at_once: Option<u64>,
    /// Absent leaves it as it is.
    memory_gb: Option<u64>,
}

async fn set_music_analysis(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<SetMusicAnalysis>,
) -> Result<StatusCode> {
    let values: Vec<_> = [
        (settings::SONIC_TRACKS, data.tracks_at_once),
        (settings::SONIC_MEMORY, data.memory_gb),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name, Some(value?.to_string()))))
    .collect();
    save(&pool, &actor, "music_analysis.configured", &values).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
struct ModelDownload {
    /// Models that were not installed when the request arrived.
    missing: usize,
    /// The download job. Null when nothing is missing.
    job_id: Option<i64>,
}

async fn download_models(
    actor: Admin,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<ModelDownload>)> {
    let missing = sonic::inventory()
        .await
        .map_err(ApiError::unavailable)?
        .iter()
        .filter(|model| !model.installed)
        .count();
    let mut job_id = None;
    if missing > 0 {
        let mut tx = pool.begin().await?;
        let id = sonic::queue::request_models(&pool, &mut tx)
            .await
            .map_err(ApiError::unavailable)?;
        audit(&mut tx, &actor, "music_analysis.models_requested", id).await?;
        tx.commit().await?;
        job_id = Some(id);
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(ModelDownload { missing, job_id }),
    ))
}
