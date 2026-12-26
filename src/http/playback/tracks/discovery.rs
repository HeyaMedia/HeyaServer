//! File-bound subtitle offers from OpenSubtitles.
use std::{
    collections::VecDeque,
    io::SeekFrom,
    sync::LazyLock,
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::post_with};
use axum::{
    Json,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::{Mutex, Semaphore},
};
use uuid::Uuid;

use super::super::{
    ApiError, Identity, Result, Session, bad, files, live, preference, protected, render,
    source_access,
};
use super::{
    LANGUAGES, Language, clean_tag, downloads, external_track_id, language, normalize,
    opensubtitles::{self, Account, Refusal, Search, Title},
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
pub(super) enum DiscoveryRequest {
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
pub(super) enum Discovery {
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
        /// The stored subtitle, for `DELETE /v1/files/{file}/subtitles/{subtitle}`.
        subtitle: Uuid,
        remaining: Option<u32>,
    },
    Limited {
        /// The allowance of the whole server is used up.
        quota: bool,
        /// This account used up its own part of the day.
        share: bool,
        retry_seconds: u64,
    },
    Failed {
        reason: &'static str,
    },
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SubtitleMatch")]
pub(super) struct Match {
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
    fn identity(&self) -> Option<Title> {
        let positive = |s: &str| s.parse::<u64>().ok().filter(|v| *v > 0);
        let tmdb = self.tmdb.as_deref().and_then(positive);
        let imdb = self
            .imdb
            .as_deref()
            .and_then(|s| positive(s.strip_prefix("tt").unwrap_or(s)));
        match self.kind.as_str() {
            "movie" => Some(match tmdb {
                Some(tmdb) => Title::Movie { tmdb },
                None => Title::ImdbMovie { imdb: imdb? },
            }),
            "episode" if self.episode? > 0 => {
                let season = self.season?.try_into().ok()?;
                let episode = self.episode?.try_into().ok()?;
                Some(match tmdb {
                    Some(series) => Title::Episode {
                        series,
                        season,
                        episode,
                    },
                    None => Title::ImdbEpisode {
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
async fn video(pool: &PgPool, session: &Session, scope: Scope) -> Result<Video> {
    let (file, item) = match scope {
        Scope::Playback(playback) => {
            sqlx::query_as::<_, (Uuid, Uuid)>(files::active_ticket!(
                "SELECT f.id,p.entity_id",
                "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.entity_id IS NOT NULL"
            ))
            .bind(playback)
            .bind(session.id)
            .bind(&session.digest)
            .fetch_one(pool)
            .await?
        }
        Scope::Item { item, file, .. } => (file, item),
    };
    let video = sqlx::query_as(source_access!(
        "SELECT f.id AS file_id,f.library_path_id,f.path,f.content_stamp AS stamp,f.container,
            i.id AS item_id,i.kind,tvdb.season,tvdb.number AS episode,
            (SELECT value FROM entities_details WHERE entity_id=owner.id AND key='tmdb' ORDER BY ordinal LIMIT 1) AS tmdb,
            (SELECT value FROM entities_details WHERE entity_id=owner.id AND key='imdb' ORDER BY ordinal LIMIT 1) AS imdb,
            (SELECT value FROM config WHERE account_id=a.id AND key='subtitles') AS preference",
        "AND i.id=$4 AND i.kind IN ('movie','episode')",
        "JOIN entity_files link ON link.file_id=f.id
         JOIN entities i ON i.id=link.entity_id AND i.library_id=l.id AND i.available
         LEFT JOIN entities season ON i.kind='episode' AND season.id=i.parent_id AND season.kind='season'
              AND season.library_id=l.id AND season.available
         LEFT JOIN tvdb_episodes tvdb ON tvdb.id=i.id AND season.id IS NOT NULL
         LEFT JOIN entities owner ON owner.id=CASE WHEN i.kind='movie' THEN i.id ELSE season.parent_id END
              AND owner.library_id=l.id AND owner.available AND owner.kind IN ('movie','series')"
    ))
    .bind(file)
    .bind(session.id)
    .bind(&session.digest)
    .bind(item)
    .fetch_one(pool)
    .await?;
    if let Scope::Playback(playback) = scope {
        super::super::recall(pool, playback).await?;
        live::require(playback)?;
    }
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
    identity: Title,
    hash: Option<String>,
}

/// What a lookup is for: a running playback, or one file of an item's page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Playback(Uuid),
    Item {
        session: Uuid,
        item: Uuid,
        file: Uuid,
    },
}

struct Offer {
    scope: Scope,
    choice: Uuid,
    /// The file at OpenSubtitles.
    remote: i64,
    binding: Binding,
    language: String,
    forced: bool,
    hearing_impaired: bool,
    release: String,
    until: Instant,
}

static OFFERS: LazyLock<Mutex<VecDeque<Offer>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
static ACQUIRE: Mutex<()> = Mutex::const_new(());
static SLOTS: Semaphore = Semaphore::const_new(4);

fn failure(refusal: Refusal) -> Discovery {
    match refusal {
        Refusal::CredentialsRejected => Discovery::Disabled {
            reason: "credentials_rejected",
        },
        Refusal::Expired => Discovery::Failed { reason: "expired" },
        Refusal::InvalidSubtitle => Discovery::Failed {
            reason: "invalid_subtitle",
        },
        Refusal::Limited { retry_seconds } => Discovery::Limited {
            quota: false,
            share: false,
            retry_seconds,
        },
        Refusal::Quota { retry_seconds } => Discovery::Limited {
            quota: true,
            share: false,
            retry_seconds,
        },
        Refusal::Unavailable => Discovery::Failed {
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
    respond(&pool, &session, Scope::Playback(id), request).await
}

pub(super) async fn respond(
    pool: &PgPool,
    session: &Session,
    scope: Scope,
    request: DiscoveryRequest,
) -> Result<Json<Discovery>> {
    let _slot = SLOTS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let current = video(pool, session, scope).await?;
    let may = session.rights.permissions.may_fetch_subtitles;
    if !may || opensubtitles::daily(pool).await? == 0 {
        return Ok(Json(Discovery::Disabled {
            reason: "not_allowed",
        }));
    }
    let Some(account) = Account::read(pool).await? else {
        return Ok(Json(Discovery::Disabled {
            reason: "not_configured",
        }));
    };
    let Some(identity) = current.identity() else {
        return Ok(Json(Discovery::Disabled {
            reason: "missing_identity",
        }));
    };
    if matches!(request, DiscoveryRequest::Status) {
        if let Err(refusal) = opensubtitles::ready(&account) {
            return Ok(Json(failure(refusal)));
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
        hash: fingerprint(pool, &current).await?,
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
            let search = Search {
                identity: &binding.identity,
                moviehash: binding.hash.as_deref(),
                language: short,
                hearing_impaired,
                forced,
            };
            let found = match opensubtitles::search(&account, &search).await {
                Ok(found) => found,
                Err(refusal) => return Ok(Json(failure(refusal))),
            };
            check(pool, session, scope, &binding).await?;
            let mut offers = OFFERS.lock().await;
            offers.retain(|entry| entry.until > Instant::now() && entry.scope != scope);
            let mut matches = Vec::new();
            for one in found {
                let choice = Uuid::new_v4();
                if offers.len() >= 512 {
                    offers.pop_front();
                }
                offers.push_back(Offer {
                    scope,
                    choice,
                    remote: one.file,
                    binding: binding.clone(),
                    language: language.clone(),
                    forced,
                    hearing_impaired,
                    release: one.release.clone(),
                    until: Instant::now() + Duration::from_secs(285),
                });
                let confidence = match (&binding.identity, one.fingerprint) {
                    (_, true) => "file",
                    (Title::Movie { .. } | Title::ImdbMovie { .. }, _) => "movie",
                    _ => "episode",
                };
                matches.push(Match {
                    choice,
                    release: one.release,
                    confidence,
                    trusted: one.trusted,
                    downloads: one.downloads,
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
                        && o.scope == scope
                        && o.binding == binding
                        && o.until > Instant::now()
                });
                index.and_then(|i| offers.remove(i))
            };
            let Some(offer) = offer else {
                return Ok(Json(failure(Refusal::Expired)));
            };
            let _acquire = ACQUIRE
                .try_lock()
                .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
            // Somebody took the same one for this file before. It costs nothing.
            if let Some(subtitle) = downloads::kept(pool, binding.file, offer.remote).await? {
                return Ok(Json(Discovery::Acquired {
                    track: external_track_id(subtitle),
                    subtitle,
                    remaining: None,
                }));
            }
            if !downloads::room(pool, binding.file).await? {
                return Ok(Json(Discovery::Failed {
                    reason: "cache_full",
                }));
            }
            let Some(day) = opensubtitles::count(pool, session.user).await? else {
                return Ok(Json(Discovery::Limited {
                    quota: false,
                    share: true,
                    retry_seconds: until_tomorrow(),
                }));
            };
            let mut spent = false;
            let fetched = opensubtitles::fetch(&account, offer.remote, &mut spent).await;
            if !spent {
                opensubtitles::give_back(pool, session.user, day).await?;
            }
            let (srt, remaining) = match fetched {
                Ok(fetched) => fetched,
                Err(refusal) => return Ok(Json(failure(refusal))),
            };
            if srt.len() > 524_288 || srt.contains('\0') || !srt.contains(" --> ") {
                return Ok(Json(failure(Refusal::InvalidSubtitle)));
            }
            let vtt = match render::sidecar_subtitle(srt.as_bytes(), "subrip").await {
                Ok(data)
                    if data.len() as u64 <= render::MAX_SIDECAR
                        && data.windows(5).any(|s| s == b" --> ") =>
                {
                    data
                }
                _ => return Ok(Json(failure(Refusal::InvalidSubtitle))),
            };
            check(pool, session, scope, &binding).await?;
            let release = Some(clean_tag(&offer.release)).filter(|name| !name.is_empty());
            let mut tx = pool.begin().await?;
            let name = downloads::store(&mut tx, vtt).await?;
            // The same text twice keeps one row, and its first downloader.
            let (target, insert) = match scope {
                Scope::Playback(playback) => (
                    playback,
                    files::active_ticket!(
                        "INSERT INTO file_streams (file_id,kind,source,codec,external_path,language,
                            title,is_forced,hearing_impaired,provider,downloaded_by,provider_file)
                         SELECT f.id,'subtitle','download','webvtt',$6,$7,$8,$9,$10,'opensubtitles',a.id,$11",
                        "AND p.id=$1 AND s.id=$2 AND s.token_hash=$3 AND p.entity_id=$4
                           AND f.content_stamp=$5
                         ON CONFLICT (file_id,source,stream_index,external_path) DO UPDATE
                            SET downloaded_by=coalesce(file_streams.downloaded_by,excluded.downloaded_by),
                                provider_file=coalesce(file_streams.provider_file,excluded.provider_file)
                         RETURNING id"
                    ),
                ),
                Scope::Item { file, .. } => (
                    file,
                    source_access!(
                        "INSERT INTO file_streams (file_id,kind,source,codec,external_path,language,
                            title,is_forced,hearing_impaired,provider,downloaded_by,provider_file)
                         SELECT f.id,'subtitle','download','webvtt',$6,$7,$8,$9,$10,'opensubtitles',a.id,$11",
                        "AND f.content_stamp=$5 AND EXISTS (SELECT FROM entity_files link
                             JOIN entities e ON e.id=link.entity_id AND e.library_id=l.id AND e.available
                             WHERE link.file_id=f.id AND e.id=$4)
                         ON CONFLICT (file_id,source,stream_index,external_path) DO UPDATE
                            SET downloaded_by=coalesce(file_streams.downloaded_by,excluded.downloaded_by),
                                provider_file=coalesce(file_streams.provider_file,excluded.provider_file)
                         RETURNING id"
                    ),
                ),
            };
            let subtitle: Uuid = sqlx::query_scalar(insert)
                .bind(target)
                .bind(session.id)
                .bind(&session.digest)
                .bind(binding.item)
                .bind(&binding.stamp)
                .bind(name)
                .bind(offer.language)
                .bind(release)
                .bind(offer.forced)
                .bind(offer.hearing_impaired)
                .bind(offer.remote)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(Json(Discovery::Acquired {
                track: external_track_id(subtitle),
                subtitle,
                remaining,
            }))
        }
    }
}

/// The shares begin anew at midnight UTC.
fn until_tomorrow() -> u64 {
    let now = chrono::Utc::now().timestamp().rem_euclid(86_400);
    (86_400 - now).unsigned_abs()
}

async fn check(pool: &PgPool, session: &Session, scope: Scope, binding: &Binding) -> Result<()> {
    let fresh = video(pool, session, scope).await?;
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
