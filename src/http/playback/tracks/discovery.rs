//! File-bound subtitle offers. Only the metadata service knows the provider account.
use std::{
    collections::VecDeque,
    io::SeekFrom,
    path::{Path as FsPath, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::post_with};
use axum::{
    Json,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
};
use heya_metadata_client::{
    Client,
    api::subtitles::{SubtitleIdentity, SubtitleReply, SubtitleRequest},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, Semaphore},
};
use uuid::Uuid;

use super::super::{
    ApiError, Identity, Result, Session, bad, files, hidden, live, preference, protected, render,
};
use super::{
    ExternalSubtitle, LANGUAGES, Language, Track, external_track_id, label, language, normalize,
    scanned_subtitles,
};

pub(in crate::http::playback) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/play/{id}/subtitles",
            post_with(discover, |op| {
                protected(op)
                    .id("discoverSubtitles")
                    .tag("Playback")
                    .summary("Check, search or acquire subtitles for this active video")
                    .response::<200, Json<Discovery>>()
            }),
        )
        .layer(DefaultBodyLimit::max(2048))
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum DiscoveryRequest {
    Status,
    Search {
        language: String,
        hearing_impaired: bool,
        forced: bool,
    },
    Acquire {
        choice: Uuid,
    },
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Discovery {
    Ready {
        languages: Vec<Language>,
        preferred: String,
    },
    Disabled {
        reason: &'static str,
    },
    Matches {
        candidates: Vec<Match>,
    },
    Acquired {
        track: i32,
        remaining: Option<u32>,
    },
    Limited {
        quota: bool,
        retry_seconds: u64,
    },
    Failed {
        reason: &'static str,
    },
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SubtitleMatch")]
struct Match {
    choice: Uuid,
    release: String,
    confidence: &'static str,
    trusted: bool,
    downloads: u64,
}

#[derive(sqlx::FromRow)]
struct Video {
    file_id: Uuid,
    #[sqlx(flatten)]
    file: files::LocalFile,
    item_id: Uuid,
    kind: String,
    tmdb: Option<String>,
    imdb: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    preference: Option<String>,
}

impl Video {
    fn identity(&self) -> Option<SubtitleIdentity> {
        let positive = |s: &str| s.parse::<u64>().ok().filter(|v| *v > 0);
        let tmdb = self.tmdb.as_deref().and_then(positive);
        let imdb = self
            .imdb
            .as_deref()
            .and_then(|s| positive(s.strip_prefix("tt").unwrap_or(s)));
        match self.kind.as_str() {
            "movie" => Some(match tmdb {
                Some(tmdb) => SubtitleIdentity::Movie { tmdb },
                None => SubtitleIdentity::ImdbMovie { imdb: imdb? },
            }),
            "episode" if self.episode? > 0 => {
                let season = self.season?.try_into().ok()?;
                let episode = self.episode?.try_into().ok()?;
                Some(match tmdb {
                    Some(series) => SubtitleIdentity::Episode {
                        series,
                        season,
                        episode,
                    },
                    None => SubtitleIdentity::ImdbEpisode {
                        series: imdb?,
                        season,
                        episode,
                    },
                })
            }
            _ => None,
        }
    }
}

// Require the item, source, grant, session and current file stamp in the same snapshot.
// A series ID cannot stand in for an episode without both numbers.
async fn video(pool: &PgPool, session: &Session, playback: Uuid) -> Result<Video> {
    let video = sqlx::query_as(files::active_ticket!(
        "SELECT f.id AS file_id,f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
            i.id AS item_id,i.kind,se.season_number AS season,ep.episode_number AS episode,
            (SELECT value FROM entities_details WHERE entity_id=owner.id AND key='tmdb' ORDER BY ordinal LIMIT 1) AS tmdb,
            (SELECT value FROM entities_details WHERE entity_id=owner.id AND key='imdb' ORDER BY ordinal LIMIT 1) AS imdb,
            (SELECT value FROM config WHERE account_id=p.account_id AND key='subtitles') AS preference",
        "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND i.kind IN ('movie','episode')",
        "JOIN entities i ON i.id=p.entity_id AND i.library_id=l.id AND i.available
         LEFT JOIN tv_episodes ep ON ep.id=i.id
         LEFT JOIN entities season ON i.kind='episode' AND season.id=i.parent_id AND season.kind='season'
              AND season.library_id=l.id AND season.available
         LEFT JOIN tv_seasons se ON se.id=season.id
         LEFT JOIN entities owner ON owner.id=CASE WHEN i.kind='movie' THEN i.id ELSE season.parent_id END
              AND owner.library_id=l.id AND owner.available AND owner.kind IN ('movie','series')"
    )).bind(playback).bind(session.id).bind(&session.digest).fetch_one(pool).await?;
    live::require(playback)?;
    Ok(video)
}

// OpenSubtitles moviehash reads two 64 KiB windows of the checked descriptor.
async fn fingerprint(pool: &PgPool, video: &Video) -> Result<Option<String>> {
    let mut file = files::open(pool, &video.file).await?;
    let size = file.size();
    if size < 131_072 {
        return Ok(None);
    }
    let mut buffer = vec![0; 65_536];
    let mut hash = size;
    for offset in [0, size - 65_536] {
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(ApiError::unavailable)?;
        file.read_exact(&mut buffer)
            .await
            .map_err(ApiError::unavailable)?;
        for word in buffer.chunks_exact(8) {
            hash = hash.wrapping_add(u64::from_le_bytes(
                word.try_into().expect("eight-byte chunk"),
            ));
        }
    }
    Ok(Some(format!("{hash:016x}")))
}

#[derive(Clone, PartialEq, Eq)]
struct Binding {
    account: Uuid,
    file: Uuid,
    stamp: String,
    item: Uuid,
    identity: SubtitleIdentity,
    hash: Option<String>,
}

struct Offer {
    playback: Uuid,
    choice: Uuid,
    binding: Binding,
    language: String,
    forced: bool,
    hearing_impaired: bool,
    until: Instant,
}

#[derive(sqlx::FromRow)]
struct Download {
    id: Uuid,
    external_path: String,
    language: String,
    title: String,
    forced: bool,
    stamp: String,
}

static OFFERS: LazyLock<Mutex<VecDeque<Offer>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
static ACQUIRE: Mutex<()> = Mutex::const_new(());
static SLOTS: Semaphore = Semaphore::const_new(4);
const CACHE_TTL: Duration = Duration::from_secs(8 * 3600);
const MAX_DOWNLOAD: u64 = 1 << 20;

// Derive the entire name on the server. Account scoping preserves the private download list.
fn cache_name(account: Uuid, file: Uuid, stamp: &str, stream: Uuid) -> String {
    format!(
        "{account}.{file}.{}.{stream}.vtt",
        hex::encode(crate::account::digest(stamp))
    )
}

fn cache_dir() -> PathBuf {
    crate::storage::dir("subtitles")
}

async fn cache_open(path: &FsPath) -> Result<crate::library::volume::File> {
    use crate::library::volume::{Kind, Volume};
    let root = path.parent().and_then(FsPath::to_str).ok_or_else(hidden)?;
    let name = path.file_name().map(FsPath::new).ok_or_else(hidden)?;
    let volume = Volume::local(root, None);
    let stat = volume.stat(name).await.map_err(|_| hidden())?;
    if stat.kind != Kind::File || !(1..=MAX_DOWNLOAD).contains(&stat.size) {
        return Err(hidden());
    }
    volume
        .checked(name, &volume.stamp(name, &stat))
        .await
        .map_err(|_| hidden())
}

async fn room(pool: &PgPool) -> Result<bool> {
    let root = cache_dir();
    fs::create_dir_all(&root)
        .await
        .map_err(ApiError::unavailable)?;
    let mut files = fs::read_dir(root).await.map_err(ApiError::unavailable)?;
    let mut retained = 0;
    while let Some(file) = files.next_entry().await.map_err(ApiError::unavailable)? {
        let name = file.file_name();
        let Some(name) = name.to_str() else { continue };
        let parts: Vec<_> = name.split('.').collect();
        let [account, media, stamp, stream, "vtt"] = parts.as_slice() else {
            continue;
        };
        if [account, media, stream]
            .iter()
            .any(|id| Uuid::parse_str(id).is_err())
            || stamp.len() != 64
            || !stamp.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            continue;
        }
        let meta = fs::symlink_metadata(file.path())
            .await
            .map_err(ApiError::unavailable)?;
        if !meta.is_file() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age > CACHE_TTL);
        if expired {
            sqlx::query("DELETE FROM file_streams s WHERE s.source='download' AND s.external_path=$1
                         AND NOT EXISTS (SELECT FROM playback_sessions p WHERE p.subtitle_stream_id=s.id AND p.expires_at>clock_timestamp())")
                .bind(name).execute(pool).await?;
            let retained_in_db: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM file_streams WHERE source='download' AND external_path=$1)")
                .bind(name).fetch_one(pool).await?;
            if !retained_in_db {
                fs::remove_file(file.path())
                    .await
                    .map_err(ApiError::unavailable)?;
                continue;
            }
        }
        retained += 1;
    }
    Ok(retained < 64)
}

const DOWNLOAD_FROM: &str = "
    FROM file_streams stream JOIN library_files f ON f.id=stream.file_id
    JOIN library_paths root ON root.id=f.library_path_id JOIN libraries l ON l.id=root.library_id
    JOIN library_access g ON g.library_id=l.id JOIN accounts a ON a.id=g.account_id
    WHERE f.id=$1 AND a.id=$2 AND NOT a.disabled AND l.removed_at IS NULL AND f.status='ok'
      AND stream.kind='subtitle' AND stream.source='download' AND stream.codec='webvtt'
      AND starts_with(stream.external_path,a.id::text || '.')";

pub(super) async fn listing(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
) -> Result<Vec<(Track, ExternalSubtitle)>> {
    let rows: Vec<Download> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT stream.id,stream.external_path,stream.language,stream.title,stream.is_forced AS forced,
                f.content_stamp AS stamp {DOWNLOAD_FROM} ORDER BY stream.id",
    ))).bind(file).bind(account).fetch_all(pool).await?;
    let mut tracks = Vec::new();
    for row in rows {
        let expected = cache_name(account, file, &row.stamp, row.id);
        if row.external_path != expected {
            continue;
        }
        let recent = fs::symlink_metadata(cache_dir().join(expected))
            .await
            .ok()
            .is_some_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|time| time.elapsed().ok())
                        .is_some_and(|age| age <= CACHE_TTL)
            });
        if recent {
            tracks.push((
                Track {
                    commentary: false,
                    id: external_track_id(row.id),
                    language: row.language,
                    label: row.title,
                    codec: "webvtt".into(),
                    default: false,
                    forced: row.forced,
                    external: true,
                    selected: false,
                },
                ExternalSubtitle {
                    file_id: row.id,
                    revision: row.stamp,
                },
            ));
        }
    }
    Ok(tracks)
}

pub(super) async fn delivery(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    selection: &ExternalSubtitle,
) -> Result<Option<Vec<u8>>> {
    let row: Option<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT stream.external_path,f.content_stamp {DOWNLOAD_FROM} AND stream.id=$3",
    )))
    .bind(file)
    .bind(account)
    .bind(selection.file_id)
    .fetch_optional(pool)
    .await?;
    let Some((path, stamp)) = row else {
        return Ok(None);
    };
    let expected = cache_name(account, file, &stamp, selection.file_id);
    if path != expected || stamp != selection.revision {
        return Err(hidden());
    }
    let reader = cache_open(&cache_dir().join(expected)).await?;
    let len = reader.size();
    let mut bytes = Vec::new();
    reader
        .take(MAX_DOWNLOAD + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(ApiError::unavailable)?;
    if bytes.len() as u64 != len {
        return Err(hidden());
    }
    Ok(Some(bytes))
}

fn metadata() -> Option<Client> {
    let token = std::env::var("HEYA_METADATA_TOKEN").ok()?;
    let base =
        std::env::var("HEYA_METADATA_URL").unwrap_or_else(|_| "http://127.0.0.1:3071".into());
    Client::new(&base, &token).ok()
}

fn failure(reply: SubtitleReply) -> Discovery {
    match reply {
        SubtitleReply::Disabled => Discovery::Disabled {
            reason: "not_configured",
        },
        SubtitleReply::CredentialsRejected => Discovery::Disabled {
            reason: "credentials_rejected",
        },
        SubtitleReply::Expired => Discovery::Failed { reason: "expired" },
        SubtitleReply::InvalidSubtitle => Discovery::Failed {
            reason: "invalid_subtitle",
        },
        SubtitleReply::Limited { retry_seconds } => Discovery::Limited {
            quota: false,
            retry_seconds,
        },
        SubtitleReply::Quota { retry_seconds } => Discovery::Limited {
            quota: true,
            retry_seconds,
        },
        _ => Discovery::Failed {
            reason: "unavailable",
        },
    }
}

async fn discover(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(request): Json<DiscoveryRequest>,
) -> Result<Json<Discovery>> {
    let _slot = SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let current = video(&pool, &session, id).await?;
    let Some(client) = metadata() else {
        return Ok(Json(failure(SubtitleReply::Disabled)));
    };
    let Some(identity) = current.identity() else {
        return Ok(Json(Discovery::Disabled {
            reason: "missing_identity",
        }));
    };
    if matches!(request, DiscoveryRequest::Status) {
        let status = client
            .subtitles(&SubtitleRequest::Status)
            .await
            .unwrap_or(SubtitleReply::Unavailable);
        if !matches!(status, SubtitleReply::Ready) {
            return Ok(Json(failure(status)));
        }
        let preferred = normalize(
            current
                .preference
                .as_deref()
                .and_then(|raw| preference("subtitles", raw))
                .unwrap_or_default(),
        );
        return Ok(Json(Discovery::Ready {
            preferred: if LANGUAGES.iter().any(|(code, _, _)| *code == preferred) {
                preferred
            } else {
                "eng".into()
            },
            languages: LANGUAGES
                .iter()
                .map(|(code, _, _)| language(code))
                .collect(),
        }));
    }
    let binding = Binding {
        account: session.user,
        file: current.file_id,
        stamp: current.file.stamp.clone(),
        item: current.item_id,
        identity,
        hash: fingerprint(&pool, &current).await?,
    };
    match request {
        DiscoveryRequest::Status => unreachable!(),
        DiscoveryRequest::Search {
            language,
            hearing_impaired,
            forced,
        } => {
            let short = LANGUAGES
                .iter()
                .find(|(code, _, _)| *code == language)
                .ok_or_else(|| bad("invalid_language"))?
                .1;
            let search = SubtitleRequest::Search {
                identity: binding.identity.clone(),
                moviehash: binding.hash.clone(),
                language: short.into(),
                hearing_impaired,
                forced,
            };
            let response = client
                .subtitles(&search)
                .await
                .unwrap_or(SubtitleReply::Unavailable);
            let SubtitleReply::Matches { candidates } = response else {
                return Ok(Json(failure(response)));
            };
            check(&pool, &session, id, &binding).await?;
            let mut offers = OFFERS.lock().await;
            offers.retain(|entry| entry.until > Instant::now() && entry.playback != id);
            let mut matches = Vec::new();
            for candidate in candidates.into_iter().take(12) {
                if offers.len() >= 512 {
                    offers.pop_front();
                }
                offers.push_back(Offer {
                    playback: id,
                    choice: candidate.choice,
                    binding: binding.clone(),
                    language: language.clone(),
                    forced,
                    hearing_impaired,
                    until: Instant::now() + Duration::from_secs(285),
                });
                let confidence = match (&binding.identity, candidate.fingerprint) {
                    (_, true) => "file",
                    (SubtitleIdentity::Movie { .. } | SubtitleIdentity::ImdbMovie { .. }, _) => {
                        "movie"
                    }
                    _ => "episode",
                };
                matches.push(Match {
                    choice: candidate.choice,
                    release: candidate.release,
                    confidence,
                    trusted: candidate.trusted,
                    downloads: candidate.downloads,
                });
            }
            Ok(Json(Discovery::Matches {
                candidates: matches,
            }))
        }
        DiscoveryRequest::Acquire { choice } => {
            let offer = {
                let mut offers = OFFERS.lock().await;
                let index = offers.iter().position(|o| {
                    o.choice == choice
                        && o.playback == id
                        && o.binding == binding
                        && o.until > Instant::now()
                });
                index.and_then(|i| offers.remove(i))
            };
            let Some(offer) = offer else {
                return Ok(Json(failure(SubtitleReply::Expired)));
            };
            let local = scanned_subtitles(&pool, current.file_id, session.user).await?;
            let _acquire = ACQUIRE
                .try_lock()
                .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
            if !room(&pool).await? {
                return Ok(Json(Discovery::Failed {
                    reason: "cache_full",
                }));
            }
            let response = client
                .subtitles(&SubtitleRequest::Acquire { choice })
                .await
                .unwrap_or(SubtitleReply::Unavailable);
            let SubtitleReply::Downloaded { srt, remaining } = response else {
                return Ok(Json(failure(response)));
            };
            if srt.len() > 524_288 || srt.contains('\0') || !srt.contains(" --> ") {
                return Ok(Json(failure(SubtitleReply::InvalidSubtitle)));
            }
            let vtt = match render::sidecar_subtitle(srt.as_bytes(), "subrip").await {
                Ok(data) if data.len() <= 1_048_576 && data.windows(5).any(|s| s == b" --> ") => {
                    data
                }
                _ => return Ok(Json(failure(SubtitleReply::InvalidSubtitle))),
            };
            check(&pool, &session, id, &binding).await?;
            let downloaded = listing(&pool, binding.account, binding.file).await?;
            let (stream, track) = loop {
                let id = Uuid::now_v7();
                let track = external_track_id(id);
                if !downloaded.iter().any(|(download, _)| download.id == track)
                    && !local
                        .iter()
                        .any(|row| row.track().is_some_and(|local| local.id == track))
                {
                    break (id, track);
                }
            };
            let mut name = format!("{} · OpenSubtitles", label(&offer.language));
            if offer.hearing_impaired {
                name.push_str(" · SDH");
            }
            if offer.forced {
                name.push_str(" · Forced");
            }
            let relative = cache_name(binding.account, binding.file, &binding.stamp, stream);
            let path = cache_dir().join(&relative);
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .map_err(ApiError::unavailable)?;
            let publish = async {
                output.write_all(&vtt).await.map_err(ApiError::unavailable)?;
                output.sync_all().await.map_err(ApiError::unavailable)?;
                sqlx::query(files::active_ticket!(
                    "INSERT INTO file_streams (id,file_id,kind,source,codec,external_path,language,title,is_forced)
                     SELECT $6,f.id,'subtitle','download','webvtt',$7,$8,$9,$10",
                    "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.entity_id=$4 AND f.content_stamp=$5 RETURNING id"
                )).bind(id).bind(session.id).bind(&session.digest).bind(binding.item).bind(&binding.stamp)
                    .bind(stream).bind(relative).bind(offer.language).bind(name).bind(offer.forced)
                    .fetch_one(&pool).await?;
                Ok::<_, ApiError>(())
            }.await;
            drop(output);
            if let Err(error) = publish {
                let _ = fs::remove_file(path).await;
                return Err(error);
            }
            Ok(Json(Discovery::Acquired { track, remaining }))
        }
    }
}

async fn check(pool: &PgPool, session: &Session, playback: Uuid, binding: &Binding) -> Result<()> {
    let fresh = video(pool, session, playback).await?;
    if fresh.file_id != binding.file
        || fresh.file.stamp != binding.stamp
        || fresh.item_id != binding.item
        || fresh.identity().as_ref() != Some(&binding.identity)
        || fingerprint(pool, &fresh).await? != binding.hash
    {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    Ok(())
}
