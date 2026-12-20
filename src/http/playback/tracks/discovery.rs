//! File-bound subtitle offers. Only the metadata service knows the provider account.
use std::{collections::VecDeque, io::SeekFrom, sync::LazyLock, time::{Duration, Instant}};

use aide::axum::{ApiRouter, routing::post_with};
use axum::{Json, extract::{DefaultBodyLimit, Path, State}, http::StatusCode};
use heya_metadata_client::{Client, api::subtitles::{SubtitleIdentity, SubtitleReply, SubtitleRequest}};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::{io::{AsyncReadExt, AsyncSeekExt}, sync::{Mutex, Semaphore}};
use uuid::Uuid;

use super::{LANGUAGES, Language, Track, ExternalSubtitle, label, language, normalize, scanned_subtitles};
use super::super::{ApiError, Identity, Result, Session, bad, files, hidden, protected, render};

pub(in crate::http::playback) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route("/v1/play/{id}/subtitles", post_with(discover, |op| {
        protected(op).id("discoverSubtitles").tag("Playback")
            .summary("Check, search or acquire subtitles for this active video")
            .response::<200, Json<Discovery>>()
    })).layer(DefaultBodyLimit::max(2048))
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum DiscoveryRequest {
    Status,
    Search { language: String, hearing_impaired: bool, forced: bool },
    Acquire { choice: Uuid },
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Discovery {
    Ready { languages: Vec<Language>, preferred: String },
    Disabled { reason: &'static str },
    Matches { candidates: Vec<Match> },
    Acquired { track: i32, remaining: Option<u32> },
    Limited { quota: bool, retry_seconds: u64 },
    Failed { reason: &'static str },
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
        let imdb = self.imdb.as_deref().and_then(|s| positive(s.strip_prefix("tt").unwrap_or(s)));
        match self.kind.as_str() {
            "movie" => Some(match tmdb {
                Some(tmdb) => SubtitleIdentity::Movie { tmdb },
                None => SubtitleIdentity::ImdbMovie { imdb: imdb? },
            }),
            "episode" if self.episode? > 0 => {
                let season = self.season?.try_into().ok()?;
                let episode = self.episode?.try_into().ok()?;
                Some(match tmdb {
                    Some(series) => SubtitleIdentity::Episode { series, season, episode },
                    None => SubtitleIdentity::ImdbEpisode { series: imdb?, season, episode },
                })
            }
            _ => None,
        }
    }
}

// Require the item, source, grant, session and current file stamp in the same snapshot.
// A series ID cannot stand in for an episode without both numbers.
async fn video(pool: &PgPool, session: &Session, playback: Uuid) -> Result<Video> {
    Ok(sqlx::query_as("SELECT f.id file_id, l.root_path,l.link_root,f.path,f.stamp,
            f.probe#>>'{format,format_name}' AS container, i.id item_id, i.kind,
            CASE WHEN m.state='ready' THEN snap.edition#>>'{record,ids,tmdb}'
                 WHEN m.state IS NULL OR m.state IN ('queued','pending','no_match') THEN owner.ids->>'tmdb' END tmdb,
            CASE WHEN m.state='ready' THEN snap.edition#>>'{record,ids,imdb}'
                 WHEN m.state IS NULL OR m.state IN ('queued','pending','no_match') THEN owner.ids->>'imdb' END imdb,
            season.number season, i.number episode,
            (SELECT value#>>'{}' FROM profile_entry WHERE account_id=u.id AND section='preferences' AND key='subtitles') preference
        FROM playback p JOIN file_ticket t ON t.digest=p.ticket
        JOIN login_session s ON s.digest=t.session_digest JOIN account u ON u.id=s.account_id
        JOIN library_file f ON f.id=t.file_id AND t.stamp=f.stamp JOIN library l ON l.id=f.library_id
        JOIN library_access a ON a.library_id=l.id AND a.account_id=u.id
        JOIN media_source src ON src.file_id=f.id AND src.item_id=(p.plan#>>'{_intent,item_id}')::uuid
        JOIN media_item i ON i.id=src.item_id AND i.library_id=l.id AND i.available
        LEFT JOIN media_item season ON i.kind='episode' AND season.id=i.parent_id AND season.kind='season'
             AND season.library_id=l.id AND season.available
        LEFT JOIN media_item owner ON owner.id=CASE WHEN i.kind='movie' THEN i.id ELSE season.parent_id END
             AND owner.library_id=l.id AND owner.available AND owner.kind IN ('movie','tv','anime')
        LEFT JOIN metadata_item m ON m.local_id=owner.id::text
        LEFT JOIN metadata_snapshot snap ON snap.entity_id=m.entity_id AND snap.language=m.language
        WHERE p.id=$1 AND s.digest=$2 AND u.id=$3 AND u.enabled AND s.expires_at>now() AND t.expires_at>now()
            AND NOT f.retired AND f.missing_since IS NULL AND i.kind IN ('movie','episode')")
        .bind(playback).bind(&session.digest).bind(session.user).fetch_one(pool).await?)
}

// OpenSubtitles moviehash reads two 64 KiB windows of the checked descriptor.
async fn fingerprint(video: &Video) -> Result<Option<String>> {
    let (mut file, _, size) = files::open(&video.file).await?;
    if size < 131_072 { return Ok(None); }
    let mut buffer = vec![0; 65_536];
    let mut hash = size;
    for offset in [0, size - 65_536] {
        file.seek(SeekFrom::Start(offset)).await.map_err(ApiError::unavailable)?;
        file.read_exact(&mut buffer).await.map_err(ApiError::unavailable)?;
        for word in buffer.chunks_exact(8) {
            hash = hash.wrapping_add(u64::from_le_bytes(word.try_into().expect("eight-byte chunk")));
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

struct Cached {
    binding: Binding,
    track: Track,
    selection: ExternalSubtitle,
    vtt: Vec<u8>,
    until: Instant,
}

static OFFERS: LazyLock<Mutex<VecDeque<Offer>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
static CACHE: LazyLock<Mutex<Vec<Cached>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static SLOTS: Semaphore = Semaphore::const_new(4);
const REVISION: &str = "subtitle-cache-v1";

// Never hold a database connection while waiting for the provider or the cache lock.
async fn stamp(pool: &PgPool, account: Uuid, file: Uuid) -> Result<String> {
    Ok(sqlx::query_scalar("SELECT f.stamp FROM library_file f JOIN library_access a USING(library_id)
        JOIN account u ON u.id=a.account_id WHERE f.id=$1 AND a.account_id=$2 AND u.enabled
        AND NOT f.retired AND f.missing_since IS NULL").bind(file).bind(account).fetch_one(pool).await?)
}

pub(super) async fn listing(pool: &PgPool, account: Uuid, file: Uuid) -> Result<Vec<(Track, ExternalSubtitle)>> {
    let matches = |entry: &Cached| entry.binding.account == account && entry.binding.file == file;
    if !CACHE.lock().await.iter().any(matches) { return Ok(Vec::new()); }
    let stamp = stamp(pool, account, file).await?;
    let mut cache = CACHE.lock().await;
    cache.retain(|entry| entry.until > Instant::now());
    Ok(cache.iter().filter(|entry| matches(entry) && entry.binding.stamp == stamp)
        .map(|entry| (entry.track.clone(), entry.selection.clone())).collect())
}

pub(super) async fn delivery(pool: &PgPool, account: Uuid, file: Uuid, selection: &ExternalSubtitle) -> Result<Option<Vec<u8>>> {
    if selection.revision != REVISION { return Ok(None); }
    let stamp = stamp(pool, account, file).await?;
    let mut cache = CACHE.lock().await;
    let entry = cache.iter_mut().find(|entry| entry.selection.file_id == selection.file_id
        && entry.binding.account == account && entry.binding.file == file && entry.binding.stamp == stamp
        && entry.until > Instant::now()).ok_or_else(hidden)?;
    entry.until = Instant::now() + Duration::from_secs(8 * 3600);
    Ok(Some(entry.vtt.clone()))
}

fn metadata() -> Option<Client> {
    let token = std::env::var("HEYA_METADATA_TOKEN").ok()?;
    let base = std::env::var("HEYA_METADATA_URL").unwrap_or_else(|_| "http://127.0.0.1:3071".into());
    Client::new(&base, &token).ok()
}

fn failure(reply: SubtitleReply) -> Discovery {
    match reply {
        SubtitleReply::Disabled => Discovery::Disabled { reason: "not_configured" },
        SubtitleReply::CredentialsRejected => Discovery::Disabled { reason: "credentials_rejected" },
        SubtitleReply::Expired => Discovery::Failed { reason: "expired" },
        SubtitleReply::InvalidSubtitle => Discovery::Failed { reason: "invalid_subtitle" },
        SubtitleReply::Limited { retry_seconds } => Discovery::Limited { quota: false, retry_seconds },
        SubtitleReply::Quota { retry_seconds } => Discovery::Limited { quota: true, retry_seconds },
        _ => Discovery::Failed { reason: "unavailable" },
    }
}

async fn discover(session: Session, State(pool): State<PgPool>, Path(Identity { id }): Path<Identity>,
    Json(request): Json<DiscoveryRequest>) -> Result<Json<Discovery>> {
    let _slot = SLOTS.try_acquire().map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    let current = video(&pool, &session, id).await?;
    let Some(client) = metadata() else { return Ok(Json(failure(SubtitleReply::Disabled))) };
    let Some(identity) = current.identity() else {
        return Ok(Json(Discovery::Disabled { reason: "missing_identity" }));
    };
    if matches!(request, DiscoveryRequest::Status) {
        let status = client.subtitles(&SubtitleRequest::Status).await.unwrap_or(SubtitleReply::Unavailable);
        if !matches!(status, SubtitleReply::Ready) { return Ok(Json(failure(status))); }
        let preferred = normalize(current.preference.as_deref().unwrap_or_default());
        return Ok(Json(Discovery::Ready {
            preferred: if LANGUAGES.iter().any(|(code, _, _)| *code == preferred) { preferred } else { "eng".into() },
            languages: LANGUAGES.iter().map(|(code, _, _)| language(code)).collect(),
        }));
    }
    let binding = Binding {
        account: session.user, file: current.file_id, stamp: current.file.stamp.clone(),
        item: current.item_id, identity, hash: fingerprint(&current).await?,
    };
    match request {
        DiscoveryRequest::Status => unreachable!(),
        DiscoveryRequest::Search { language, hearing_impaired, forced } => {
            let short = LANGUAGES.iter().find(|(code, _, _)| *code == language).ok_or_else(|| bad("invalid_language"))?.1;
            let search = SubtitleRequest::Search {
                identity: binding.identity.clone(), moviehash: binding.hash.clone(), language: short.into(), hearing_impaired, forced,
            };
            let response = client.subtitles(&search).await.unwrap_or(SubtitleReply::Unavailable);
            let SubtitleReply::Matches { candidates } = response else { return Ok(Json(failure(response))) };
            check(&pool, &session, id, &binding).await?;
            let mut offers = OFFERS.lock().await;
            offers.retain(|entry| entry.until > Instant::now() && entry.playback != id);
            let mut matches = Vec::new();
            for candidate in candidates.into_iter().take(12) {
                if offers.len() >= 512 { offers.pop_front(); }
                offers.push_back(Offer {
                    playback: id, choice: candidate.choice, binding: binding.clone(), language: language.clone(),
                    forced, hearing_impaired, until: Instant::now() + Duration::from_secs(285),
                });
                let confidence = match (&binding.identity, candidate.fingerprint) {
                    (_, true) => "file",
                    (SubtitleIdentity::Movie { .. } | SubtitleIdentity::ImdbMovie { .. }, _) => "movie",
                    _ => "episode",
                };
                matches.push(Match { choice: candidate.choice, release: candidate.release, confidence,
                    trusted: candidate.trusted, downloads: candidate.downloads });
            }
            Ok(Json(Discovery::Matches { candidates: matches }))
        }
        DiscoveryRequest::Acquire { choice } => {
            let offer = {
                let mut offers = OFFERS.lock().await;
                let index = offers.iter().position(|o| o.choice == choice && o.playback == id
                    && o.binding == binding && o.until > Instant::now());
                index.and_then(|i| offers.remove(i))
            };
            let Some(offer) = offer else { return Ok(Json(failure(SubtitleReply::Expired))) };
            let local = scanned_subtitles(&pool, current.file_id, session.user).await?;
            {
                let mut cache = CACHE.lock().await;
                cache.retain(|entry| entry.until > Instant::now());
                if cache.len() >= 64 { return Ok(Json(Discovery::Failed { reason: "cache_full" })); }
            }
            let response = client.subtitles(&SubtitleRequest::Acquire { choice }).await.unwrap_or(SubtitleReply::Unavailable);
            let SubtitleReply::Downloaded { srt, remaining } = response else { return Ok(Json(failure(response))) };
            if srt.len() > 524_288 || srt.contains('\0') || !srt.contains(" --> ") {
                return Ok(Json(failure(SubtitleReply::InvalidSubtitle)));
            }
            let vtt = match render::sidecar_subtitle(srt.as_bytes(), "subrip").await {
                Ok(data) if data.len() <= 1_048_576 && data.windows(5).any(|s| s == b" --> ") => data,
                _ => return Ok(Json(failure(SubtitleReply::InvalidSubtitle))),
            };
            check(&pool, &session, id, &binding).await?;
            let mut cache = CACHE.lock().await;
            if cache.len() >= 64 { return Ok(Json(Discovery::Failed { reason: "cache_full" })); }
            let (file_id, track) = loop {
                let uid = Uuid::new_v4();
                let number = -2 - (uid.as_u128() % (i32::MAX as u128)) as i32;
                if !cache.iter().any(|e| e.track.id == number)
                    && !local.iter().any(|row| row.track().is_some_and(|t| t.id == number)) { break (uid, number); }
            };
            let mut name = format!("{} · OpenSubtitles", label(&offer.language));
            if offer.hearing_impaired { name.push_str(" · SDH"); }
            if offer.forced { name.push_str(" · Forced"); }
            cache.push(Cached {
                binding, vtt, selection: ExternalSubtitle { file_id, revision: REVISION.into() },
                track: Track { id: track, language: offer.language, label: name, codec: "webvtt".into(),
                    default: false, forced: offer.forced, external: true, selected: false },
                until: Instant::now() + Duration::from_secs(8 * 3600),
            });
            Ok(Json(Discovery::Acquired { track, remaining }))
        }
    }
}

async fn check(pool: &PgPool, session: &Session, playback: Uuid, binding: &Binding) -> Result<()> {
    let fresh = video(pool, session, playback).await?;
    if fresh.file_id != binding.file || fresh.file.stamp != binding.stamp || fresh.item_id != binding.item
        || fresh.identity().as_ref() != Some(&binding.identity) || fingerprint(&fresh).await? != binding.hash
    { return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required")); }
    Ok(())
}
