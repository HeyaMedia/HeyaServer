//! Completed songs are sent to the account's ListenBrainz and Last.fm profiles
//! by River jobs. `play_events.scrobbled_at` is null while a listen waits. ListenBrainz
//! deduplicates listens, so resending after a lost answer is safe.
use std::{sync::LazyLock, time::Duration};

use anyhow::{Context as _, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, UniqueOpts, WorkContext, WorkOutcome, Worker, WorkerTimeout,
};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{metadata::tag_mbid, smb};

pub(crate) mod history;
pub(crate) mod lastfm;
pub(crate) mod playlists;

const TOKEN: &str = "listenbrainz_token";
const SCHEME: &str = "listenbrainz_token_scheme";
const USER: &str = "listenbrainz_user";
const SINCE: &str = "listenbrainz_since";
const LAST_SENT: &str = "listenbrainz_last_sent";
const ERROR: &str = "listenbrainz_error";
/// Whether loved songs are sent. A new connection starts with `true`.
const LOVES: &str = "listenbrainz_loves";
/// One key per loved or unloved song that waits, with its score.
const LOVE: &str = "listenbrainz_love:";
const STATE: &[&str] = &[SCHEME, USER, SINCE, LAST_SENT, ERROR, LOVES];
const REFUSED: &str = "token_refused";

const BATCH: i64 = 100;
const ATTEMPTS: i32 = 10;
/// Retries the sends that a job could not finish or did not see.
const SWEEP: Duration = Duration::from_secs(60);
const MAX_RESPONSE: usize = 64 << 10;

static BASE: LazyLock<String> = LazyLock::new(|| {
    std::env::var("HEYA_LISTENBRAINZ_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://api.listenbrainz.org".into())
        .trim_end_matches('/')
        .to_owned()
});

static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("heya")
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

/// Write-only. Never serialized, logged or shown by `Debug`, and wiped on drop.
pub(crate) struct Token(Zeroizing<String>);

impl Token {
    /// A token that can travel in an HTTP header.
    fn usable(&self) -> bool {
        (1..=128).contains(&self.0.len()) && self.0.bytes().all(|b| b.is_ascii_graphic())
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(redacted)")
    }
}

impl<'de> Deserialize<'de> for Token {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self(Zeroizing::new(value)))
    }
}

/// Binds a sealed token to its account. It differs from every SMB scope.
pub(crate) fn scope(account: Uuid) -> [u8; 29] {
    let mut scope = [0; 29];
    scope[..13].copy_from_slice(b"listenbrainz:");
    scope[13..].copy_from_slice(account.as_bytes());
    scope
}

#[derive(Debug, PartialEq)]
pub(crate) enum Failure {
    /// The service does not accept the token.
    Refused,
    /// The service says the request is invalid.
    Rejected,
    /// Try again, after the given time when the service states one.
    Later(Option<Duration>),
}

fn request(
    method: reqwest::Method,
    path: &str,
    token: &Token,
) -> Result<reqwest::RequestBuilder, Failure> {
    let client = CLIENT.as_ref().ok_or(Failure::Later(None))?;
    let mut header = reqwest::header::HeaderValue::from_bytes(
        Zeroizing::new(format!("Token {}", *token.0)).as_bytes(),
    )
    .map_err(|_| Failure::Refused)?;
    header.set_sensitive(true);
    Ok(client
        .request(method, format!("{}{path}", *BASE))
        .header(reqwest::header::AUTHORIZATION, header))
}

fn reset_in(response: &reqwest::Response) -> Option<Duration> {
    let seconds: u64 = response
        .headers()
        .get("x-ratelimit-reset-in")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.clamp(1, 3600)))
}

/// The user name that the token belongs to.
pub(crate) async fn validate(token: &Token) -> Result<String, Failure> {
    if !token.usable() {
        return Err(Failure::Refused);
    }
    let mut response = request(reqwest::Method::GET, "/1/validate-token", token)?
        .send()
        .await
        .map_err(|_| Failure::Later(None))?;
    match response.status().as_u16() {
        200 => {}
        400 | 401 => return Err(Failure::Refused),
        _ => return Err(Failure::Later(None)),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Later(None))? {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return Err(Failure::Later(None));
        }
        body.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| Failure::Later(None))?;
    match (body["valid"].as_bool(), body["user_name"].as_str()) {
        (Some(true), Some(name)) if !name.is_empty() && name.len() <= 256 => Ok(name.to_owned()),
        (Some(false), _) => Err(Failure::Refused),
        _ => Err(Failure::Later(None)),
    }
}

/// Success carries the pause the service asks for before the next request.
async fn submit(token: &Token, listens: &[Listen]) -> Result<Option<Duration>, Failure> {
    let response = request(reqwest::Method::POST, "/1/submit-listens", token)?
        .json(&payload(listens))
        .send()
        .await
        .map_err(|_| Failure::Later(None))?;
    match response.status().as_u16() {
        200 => Ok(response
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|left| left.as_bytes() == b"0")
            .then(|| reset_in(&response))
            .flatten()),
        400 => Err(Failure::Rejected),
        401 => Err(Failure::Refused),
        429 => Err(Failure::Later(reset_in(&response))),
        _ => Err(Failure::Later(None)),
    }
}

#[derive(Clone, sqlx::FromRow)]
struct Listen {
    id: Uuid,
    started_at: DateTime<Utc>,
    track: String,
    release: Option<String>,
    artist: Option<String>,
    recording: Option<String>,
    release_id: Option<String>,
    artist_ids: Vec<String>,
    duration_ms: Option<i64>,
}

/// Everything that leaves the server for a listen. Add nothing that names the
/// device, the library, a file, this server or the account.
fn payload(listens: &[Listen]) -> Value {
    let entries: Vec<Value> = listens
        .iter()
        .map(|listen| {
            let mut info = json!({ "media_player": "Heya" });
            if let Some(duration) = listen.duration_ms.filter(|ms| *ms > 0) {
                info["duration_ms"] = duration.into();
            }
            if let Some(id) = listen.recording.as_deref().and_then(tag_mbid) {
                info["recording_mbid"] = id.to_string().into();
            }
            if let Some(id) = listen.release_id.as_deref().and_then(tag_mbid) {
                info["release_mbid"] = id.to_string().into();
            }
            let artists: Vec<String> = listen
                .artist_ids
                .iter()
                .filter_map(|id| tag_mbid(id))
                .map(|id| id.to_string())
                .collect();
            if !artists.is_empty() {
                info["artist_mbids"] = artists.into();
            }
            let mut track = json!({
                "artist_name": listen.artist,
                "track_name": listen.track,
                "additional_info": info,
            });
            if let Some(release) = &listen.release {
                track["release_name"] = release.as_str().into();
            }
            json!({ "listened_at": listen.started_at.timestamp(), "track_metadata": track })
        })
        .collect();
    let kind = if entries.len() == 1 {
        "single"
    } else {
        "import"
    };
    json!({ "listen_type": kind, "payload": entries })
}

/// The listens of one service that wait. `sent` is its column in `play_events`.
async fn waiting(
    pool: &PgPool,
    account: Uuid,
    sent: &'static str,
    limit: i64,
) -> sqlx::Result<Vec<Listen>> {
    let filter = format!("p.account_id=$1 AND p.completed AND p.{sent} IS NULL");
    listens(pool, "play_events p", &filter, account, limit).await
}

/// The names of one song, as a listen that starts now.
async fn song(pool: &PgPool, track: Uuid) -> sqlx::Result<Option<Listen>> {
    // A song that plays now has no row yet, so this stands in for its play.
    let plays = "(SELECT uuidv7() AS id,$1::uuid AS entity_id,now() AS started_at) p";
    Ok(listens(pool, plays, "true", track, 1).await?.pop())
}

async fn listens(
    pool: &PgPool,
    plays: &str,
    filter: &str,
    id: Uuid,
    limit: i64,
) -> sqlx::Result<Vec<Listen>> {
    let sql = format!(
        "SELECT p.id,p.started_at,t.display_title AS track,al.display_title AS release,
                coalesce(credit.names,ar.display_title) AS artist,
                (SELECT value FROM entities_details WHERE entity_id=t.id AND key='musicbrainz'
                 ORDER BY ordinal LIMIT 1) AS recording,
                (SELECT value FROM entities_details WHERE entity_id=al.id
                 AND key='musicbrainz_release' ORDER BY ordinal LIMIT 1) AS release_id,
                CASE WHEN credit.names IS NULL THEN ARRAY(SELECT value FROM entities_details
                         WHERE entity_id=ar.id AND key='musicbrainz' ORDER BY ordinal LIMIT 1)
                     ELSE coalesce(credit.ids,'{{}}') END AS artist_ids,
                (SELECT max(f.duration_ms) FROM entity_files m
                 JOIN library_files f ON f.id=m.file_id AND f.status='ok' AND f.class='primary'
                 WHERE m.entity_id=t.id) AS duration_ms
         FROM {plays}
         JOIN entities t ON t.id=p.entity_id AND t.kind='track'
         LEFT JOIN entities al ON al.id=t.parent_id AND al.kind='album'
         LEFT JOIN entities ar ON ar.id=al.parent_id AND ar.kind='artist'
         LEFT JOIN LATERAL (
             SELECT string_agg(a.display_title,', ' ORDER BY a.sort_title,a.id) AS names,
                    array_agg(d.value ORDER BY a.sort_title,a.id)
                        FILTER (WHERE d.value IS NOT NULL) AS ids
             FROM music_credits c JOIN entities a ON a.id=c.artist_id
             LEFT JOIN LATERAL (SELECT value FROM entities_details
                 WHERE entity_id=a.id AND key='musicbrainz' ORDER BY ordinal LIMIT 1) d ON true
             WHERE c.entity_id=t.id AND c.role='performer'
         ) credit ON true
         WHERE {filter}
         ORDER BY p.started_at,p.id LIMIT $2"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(limit)
        .fetch_all(pool)
        .await
}

async fn put(conn: &mut PgConnection, account: Uuid, key: &str, value: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES($1,$2,$3)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
    )
    .bind(account)
    .bind(key)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

async fn forget(conn: &mut PgConnection, account: Uuid, keys: &[&str]) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=ANY($2)")
        .bind(account)
        .bind(keys)
        .execute(conn)
        .await?;
    Ok(())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// State changes of a send apply only while the account still holds the token
/// that was used. The row lock orders them with connect and disconnect.
async fn current(conn: &mut PgConnection, account: Uuid, sealed: &str) -> sqlx::Result<bool> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2 FOR UPDATE")
            .bind(account)
            .bind(TOKEN)
            .fetch_optional(conn)
            .await?;
    Ok(stored.as_deref() == Some(sealed))
}

async fn note(pool: &PgPool, account: Uuid, sealed: &str, error: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    if current(&mut tx, account, sealed).await? {
        put(&mut tx, account, ERROR, error).await?;
    }
    tx.commit().await
}

/// These listens need no further work, because they were sent or rejected.
async fn settle(
    pool: &PgPool,
    account: Uuid,
    sealed: &str,
    listens: &[Listen],
    sent: bool,
) -> sqlx::Result<()> {
    let ids: Vec<Uuid> = listens.iter().map(|listen| listen.id).collect();
    let mut tx = pool.begin().await?;
    let current = current(&mut tx, account, sealed).await?;
    sqlx::query("UPDATE play_events SET scrobbled_at=clock_timestamp() WHERE id=ANY($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    if current && sent {
        put(&mut tx, account, LAST_SENT, &now()).await?;
        forget(&mut tx, account, &[ERROR]).await?;
    } else if current {
        put(&mut tx, account, ERROR, "listen_rejected").await?;
    }
    tx.commit().await
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "listenbrainz_scrobble")]
pub(crate) struct Scrobble {
    account: Uuid,
}

pub(crate) struct Sender(pub PgPool);

impl Worker<Scrobble> for Sender {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Scrobble>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(90))
    }

    async fn work(&self, _: WorkContext, job: Job<Scrobble>) -> Result<WorkOutcome> {
        send(&self.0, job.args.account).await
    }
}

/// Send one batch. A batch that the service rejects is halved until the invalid
/// listens stand alone, so the others still arrive.
async fn send(pool: &PgPool, account: Uuid) -> Result<WorkOutcome> {
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id=$1 AND key=ANY($2)")
            .bind(account)
            .bind([TOKEN, ERROR])
            .fetch_all(pool)
            .await?;
    let value = |name| {
        stored
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let Some(sealed) = value(TOKEN) else {
        return Ok(WorkOutcome::Complete);
    };
    if value(ERROR) == Some(REFUSED) {
        return Ok(WorkOutcome::Complete);
    }
    let plain = smb::open(&scope(account), sealed, "ListenBrainz token")?;
    let token = Token(Zeroizing::new(String::from_utf8(plain.to_vec())?));
    let (listens, unnamed): (Vec<_>, Vec<_>) = waiting(pool, account, "scrobbled_at", BATCH)
        .await?
        .into_iter()
        .partition(|listen| listen.artist.is_some());
    if !unnamed.is_empty() {
        settle(pool, account, sealed, &unnamed, false).await?;
    }
    let mut batches: Vec<&[Listen]> = Vec::new();
    if !listens.is_empty() {
        batches.push(&listens);
    }
    if let Some(outcome) = feedback(pool, account, sealed, &token).await? {
        return Ok(outcome);
    }
    let mut pause = None;
    while let Some(batch) = batches.pop() {
        if let Some(pause) = pause {
            return Ok(WorkOutcome::Snooze(pause));
        }
        match submit(&token, batch).await {
            Ok(wait) => {
                settle(pool, account, sealed, batch, true).await?;
                pause = wait;
            }
            Err(Failure::Rejected) if batch.len() > 1 => {
                let (first, rest) = batch.split_at(batch.len() / 2);
                batches.extend([rest, first]);
            }
            Err(Failure::Rejected) => settle(pool, account, sealed, batch, false).await?,
            Err(Failure::Refused) => {
                note(pool, account, sealed, REFUSED).await?;
                return Ok(WorkOutcome::Complete);
            }
            Err(Failure::Later(wait)) => {
                note(pool, account, sealed, "service_unavailable").await?;
                match wait {
                    Some(wait) => return Ok(WorkOutcome::Snooze(wait)),
                    None => bail!("ListenBrainz is unavailable"),
                }
            }
        }
    }
    let more: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM play_events p JOIN entities t ON t.id=p.entity_id
         WHERE p.account_id=$1 AND p.completed AND p.scrobbled_at IS NULL AND t.kind='track')",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    Ok(if more {
        WorkOutcome::Snooze(pause.unwrap_or(Duration::from_secs(1)))
    } else {
        WorkOutcome::Complete
    })
}

async fn forget_loves(conn: &mut PgConnection, account: Uuid, prefix: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM config WHERE account_id=$1 AND starts_with(key,$2)")
        .bind(account)
        .bind(prefix)
        .execute(conn)
        .await?;
    Ok(())
}

/// Keep the newest state of songs that were loved or unloved, in the
/// transaction of that change. Nothing is kept unless the account sends loves.
pub(crate) async fn love(
    conn: &mut PgConnection,
    account: Uuid,
    songs: &[Uuid],
    loved: bool,
) -> sqlx::Result<()> {
    for (prefix, loves, token) in [
        (LOVE, LOVES, TOKEN),
        (lastfm::LOVE, lastfm::LOVES, lastfm::SESSION),
    ] {
        sqlx::query(
            "INSERT INTO config(account_id,key,value)
             SELECT $1,$3||e.id,$4 FROM entities e WHERE e.id=ANY($2) AND e.kind='track'
               AND EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$5 AND value='true')
               AND EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$6)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
        )
        .bind(account)
        .bind(songs)
        .bind(prefix)
        .bind(if loved { "1" } else { "0" })
        .bind(loves)
        .bind(token)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Queue a send now, after a change outside this module.
pub(crate) async fn wake(pool: &PgPool, account: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    enqueue(pool, &mut tx, account).await?;
    tx.commit().await?;
    Ok(())
}

/// Turn the sending of loved songs on or off. Off also drops what waits.
pub(crate) async fn set_loves(pool: &PgPool, account: Uuid, on: bool) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let connected: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2 FOR UPDATE")
            .bind(account)
            .bind(TOKEN)
            .fetch_optional(&mut *tx)
            .await?;
    if connected.is_none() {
        return Ok(false);
    }
    put(&mut tx, account, LOVES, if on { "true" } else { "false" }).await?;
    if !on {
        forget_loves(&mut tx, account, LOVE).await?;
    }
    tx.commit().await?;
    Ok(true)
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct QueuedLoves {
    /// Loved songs that this request added to the queue.
    queued: i64,
    /// Loved songs that already waited in the queue. They are not sent twice.
    already_waiting: i64,
    /// Loved songs that the service cannot identify.
    skipped: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum Service {
    ListenBrainz,
    LastFm,
}

/// Why no loved song was queued. Each value is the API's problem code.
pub(crate) enum LovesRefused {
    NotConnected,
    Off,
}

/// Queue every song that the account loves now, on request only. A waiting
/// song has one key, so a repeated request adds no second send.
pub(crate) async fn queue_loves(
    pool: &PgPool,
    account: Uuid,
    service: Service,
) -> Result<std::result::Result<QueuedLoves, LovesRefused>> {
    let (token, loves, prefix) = match service {
        Service::ListenBrainz => (TOKEN, LOVES, LOVE),
        Service::LastFm => (lastfm::SESSION, lastfm::LOVES, lastfm::LOVE),
    };
    let mut tx = pool.begin().await?;
    // The row lock orders this with disconnect and with turning loves off.
    let connected: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2 FOR UPDATE")
            .bind(account)
            .bind(token)
            .fetch_optional(&mut *tx)
            .await?;
    if connected.is_none() {
        return Ok(Err(LovesRefused::NotConnected));
    }
    let on: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$2 AND value='true')",
    )
    .bind(account)
    .bind(loves)
    .fetch_one(&mut *tx)
    .await?;
    if !on {
        return Ok(Err(LovesRefused::Off));
    }
    // The songs of the account's loved list, with the names each service uses.
    let songs: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "SELECT t.id,
                (SELECT value FROM entities_details WHERE entity_id=t.id AND key='musicbrainz'
                 ORDER BY ordinal LIMIT 1),
                ar.id IS NOT NULL
         FROM lists l JOIN list_items i ON i.list_id=l.id
         JOIN entities t ON t.id=i.entity_id AND t.kind='track'
         JOIN libraries r ON r.id=t.library_id AND r.removed_at IS NULL
         JOIN library_access a ON a.account_id=l.account_id AND a.library_id=r.id
         LEFT JOIN entities al ON al.id=t.parent_id
         LEFT JOIN entities ar ON ar.id=al.parent_id
         WHERE l.account_id=$1 AND l.type='loved'
         ORDER BY i.position",
    )
    .bind(account)
    .fetch_all(&mut *tx)
    .await?;
    let total = songs.len();
    let known: Vec<Uuid> = songs
        .into_iter()
        .filter(|(_, recording, has_artist)| match service {
            Service::ListenBrainz => recording.as_deref().and_then(tag_mbid).is_some(),
            Service::LastFm => *has_artist,
        })
        .map(|(id, ..)| id)
        .collect();
    let queued = sqlx::query(
        "INSERT INTO config(account_id,key,value)
         SELECT $1,$2||song.id::text,'1' FROM unnest($3::uuid[]) AS song(id)
         ON CONFLICT(account_id,key) DO UPDATE SET value='1',updated_at=clock_timestamp()
         WHERE config.value<>'1'",
    )
    .bind(account)
    .bind(prefix)
    .bind(&known)
    .execute(&mut *tx)
    .await?
    .rows_affected() as i64;
    enqueue(pool, &mut tx, account).await?;
    tx.commit().await?;
    Ok(Ok(QueuedLoves {
        queued,
        already_waiting: known.len() as i64 - queued,
        skipped: (total - known.len()) as i64,
    }))
}

async fn submit_feedback(
    token: &Token,
    recording: Uuid,
    score: i8,
) -> Result<Option<Duration>, Failure> {
    let response = request(
        reqwest::Method::POST,
        "/1/feedback/recording-feedback",
        token,
    )?
    .json(&json!({ "recording_mbid": recording, "score": score }))
    .send()
    .await
    .map_err(|_| Failure::Later(None))?;
    match response.status().as_u16() {
        200 => Ok(response
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|left| left.as_bytes() == b"0")
            .then(|| reset_in(&response))
            .flatten()),
        400 => Err(Failure::Rejected),
        401 => Err(Failure::Refused),
        429 => Err(Failure::Later(reset_in(&response))),
        _ => Err(Failure::Later(None)),
    }
}

/// Send the waiting loves, one request per song. Returns the outcome of the
/// job when it must stop here.
async fn feedback(
    pool: &PgPool,
    account: Uuid,
    sealed: &str,
    token: &Token,
) -> Result<Option<WorkOutcome>> {
    // A song without a MusicBrainz recording ID has nothing to send.
    let waiting: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT c.key,c.value,(SELECT d.value FROM entities_details d
             WHERE d.entity_id::text=substr(c.key,length($2)+1) AND d.key='musicbrainz'
             ORDER BY d.ordinal LIMIT 1)
         FROM config c WHERE c.account_id=$1 AND starts_with(c.key,$2)
         ORDER BY c.updated_at,c.key LIMIT $3",
    )
    .bind(account)
    .bind(LOVE)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let more = waiting.len() as i64 == BATCH;
    for (key, score, recording) in waiting {
        let mut pause = None;
        if let Some(recording) = recording.as_deref().and_then(tag_mbid) {
            match submit_feedback(token, recording, i8::from(score == "1")).await {
                Ok(wait) => pause = wait,
                Err(Failure::Rejected) => note(pool, account, sealed, "love_rejected").await?,
                Err(Failure::Refused) => {
                    note(pool, account, sealed, REFUSED).await?;
                    return Ok(Some(WorkOutcome::Complete));
                }
                Err(Failure::Later(wait)) => {
                    note(pool, account, sealed, "service_unavailable").await?;
                    match wait {
                        Some(wait) => return Ok(Some(WorkOutcome::Snooze(wait))),
                        None => bail!("ListenBrainz is unavailable"),
                    }
                }
            }
        }
        // A change made during the request stays for the next send.
        sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=$2 AND value=$3")
            .bind(account)
            .bind(key)
            .bind(score)
            .execute(pool)
            .await?;
        if let Some(pause) = pause {
            return Ok(Some(WorkOutcome::Snooze(pause)));
        }
    }
    Ok(more.then_some(WorkOutcome::Snooze(Duration::from_secs(1))))
}

/// One unfinished job per account, including one that waits for a retry.
fn options() -> InsertOpts {
    InsertOpts::default()
        .with_max_attempts(ATTEMPTS)
        .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
            riverqueue::JobState::Available,
            riverqueue::JobState::Pending,
            riverqueue::JobState::Scheduled,
            riverqueue::JobState::Retryable,
            riverqueue::JobState::Running,
        ]))
}

/// Queue a send with the change that made a listen wait.
pub(crate) async fn enqueue(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
) -> Result<()> {
    lastfm::enqueue(pool, tx, account).await?;
    let connected: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$2)")
            .bind(account)
            .bind(TOKEN)
            .fetch_one(&mut **tx)
            .await?;
    if connected {
        Client::builder(pool.clone())
            .build()?
            .insert(Scrobble { account })
            .opts(options())
            .tx(tx)
            .await?;
    }
    Ok(())
}

async fn sweep(pool: &PgPool) -> Result<()> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.account_id FROM config c
         WHERE c.key=$1 AND c.account_id IS NOT NULL
           AND NOT EXISTS (SELECT FROM config e WHERE e.account_id=c.account_id AND e.key=$2 AND e.value=$3)
           AND (EXISTS (SELECT FROM play_events p JOIN entities t ON t.id=p.entity_id
               WHERE p.account_id=c.account_id AND p.completed AND p.scrobbled_at IS NULL
                 AND t.kind='track')
             OR EXISTS (SELECT FROM config l WHERE l.account_id=c.account_id AND starts_with(l.key,$4)))",
    )
    .bind(TOKEN)
    .bind(ERROR)
    .bind(REFUSED)
    .bind(LOVE)
    .fetch_all(pool)
    .await?;
    let client = Client::builder(pool.clone()).build()?;
    for account in accounts {
        client.insert(Scrobble { account }).opts(options()).await?;
    }
    Ok(())
}

/// Recover listens whose job gave up, or finished as they completed.
pub(crate) async fn maintain(pool: &PgPool) -> Result<()> {
    let waiting = async {
        let mut timer = tokio::time::interval(SWEEP);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            if let Err(error) = sweep(pool).await {
                tracing::warn!(%error, "could not queue waiting ListenBrainz listens");
            }
            if let Err(error) = lastfm::sweep(pool).await {
                tracing::warn!(%error, "could not queue waiting Last.fm listens");
            }
            if let Err(error) = playlists::sync_due(pool).await {
                tracing::warn!(%error, "could not sync playlists");
            }
        }
    };
    // Apart from the others: comparing every song of a library takes a while.
    let arrived = async {
        let mut timer = tokio::time::interval(SWEEP);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            if let Err(error) = history::arrivals(pool).await {
                tracing::warn!(%error, "could not add the plays of songs that arrived");
            }
        }
    };
    let ((), ()) = tokio::join!(waiting, arrived);
    Ok(())
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListenBrainzScrobbling")]
pub(crate) struct Connection {
    user_name: String,
    /// Songs completed after this time are sent.
    since: DateTime<Utc>,
    last_sent_at: Option<DateTime<Utc>>,
    /// Completed songs that are not sent yet.
    waiting: i64,
    /// ListenBrainz refused the token. Listens wait until a new one is stored.
    refused: bool,
    /// Whether loved and unloved songs are sent.
    loves: bool,
}

pub(crate) async fn status(pool: &PgPool, account: Uuid) -> sqlx::Result<Option<Connection>> {
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id=$1 AND key=ANY($2)")
            .bind(account)
            .bind(STATE)
            .fetch_all(pool)
            .await?;
    let value = |name| {
        stored
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let time = |name| value(name).and_then(|v| v.parse::<DateTime<Utc>>().ok());
    let (Some(user_name), Some(since)) = (value(USER), time(SINCE)) else {
        return Ok(None);
    };
    let waiting = sqlx::query_scalar(
        "SELECT count(*) FROM play_events p JOIN entities t ON t.id=p.entity_id
         WHERE p.account_id=$1 AND p.completed AND p.scrobbled_at IS NULL AND t.kind='track'",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    Ok(Some(Connection {
        user_name: user_name.to_owned(),
        since,
        last_sent_at: time(LAST_SENT),
        waiting,
        refused: value(ERROR) == Some(REFUSED),
        loves: value(LOVES) == Some("true"),
    }))
}

/// Store a token that [`validate`] accepted. A new connection starts now. A
/// replaced token of the same ListenBrainz user keeps the listens that wait.
pub(crate) async fn connect(
    pool: &PgPool,
    account: Uuid,
    token: &Token,
    user_name: &str,
) -> Result<()> {
    let sealed = smb::seal(&scope(account), token.0.as_bytes(), "ListenBrainz token")?;
    let mut tx = pool.begin().await?;
    // Connecting twice at once must not leave two different starting points.
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    let connected: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$2)
           AND EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$3 AND value=$4)",
    )
    .bind(account)
    .bind(TOKEN)
    .bind(USER)
    .bind(user_name)
    .fetch_one(&mut *tx)
    .await?;
    if !connected {
        forget(&mut tx, account, &[LAST_SENT]).await?;
        sqlx::query(
            "UPDATE play_events SET scrobbled_at=clock_timestamp()
             WHERE account_id=$1 AND completed AND scrobbled_at IS NULL",
        )
        .bind(account)
        .execute(&mut *tx)
        .await?;
        put(&mut tx, account, SINCE, &now()).await?;
        forget_loves(&mut tx, account, LOVE).await?;
        playlists::unlink_all(&mut tx, account).await?;
        put(&mut tx, account, LOVES, "true").await?;
    }
    put(&mut tx, account, TOKEN, &sealed).await?;
    put(&mut tx, account, SCHEME, smb::SCHEME).await?;
    put(&mut tx, account, USER, user_name).await?;
    forget(&mut tx, account, &[ERROR]).await?;
    enqueue(pool, &mut tx, account).await?;
    tx.commit().await?;
    Ok(())
}

/// Forget the token first, so that a running send cannot write state again.
pub(crate) async fn disconnect(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    forget(&mut tx, account, &[TOKEN]).await?;
    forget(&mut tx, account, STATE).await?;
    forget_loves(&mut tx, account, LOVE).await?;
    playlists::unlink_all(&mut tx, account).await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listen() -> Listen {
        Listen {
            id: Uuid::new_v4(),
            started_at: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
            track: "Song".into(),
            release: Some("Record".into()),
            artist: Some("Artist".into()),
            recording: Some("11111111-1111-4111-8111-111111111111".into()),
            release_id: Some("22222222-2222-4222-8222-222222222222".into()),
            artist_ids: vec![
                "33333333-3333-4333-8333-333333333333".into(),
                "not an identifier".into(),
            ],
            duration_ms: Some(12_000),
        }
    }

    #[test]
    fn sends_the_listed_fields_and_no_others() {
        assert_eq!(
            payload(&[listen()]),
            json!({"listen_type": "single", "payload": [{
                "listened_at": 1_800_000_000,
                "track_metadata": {
                    "artist_name": "Artist",
                    "track_name": "Song",
                    "release_name": "Record",
                    "additional_info": {
                        "media_player": "Heya",
                        "duration_ms": 12_000,
                        "recording_mbid": "11111111-1111-4111-8111-111111111111",
                        "release_mbid": "22222222-2222-4222-8222-222222222222",
                        "artist_mbids": ["33333333-3333-4333-8333-333333333333"],
                    },
                },
            }]})
        );
        let bare = Listen {
            release: None,
            recording: None,
            release_id: None,
            artist_ids: Vec::new(),
            duration_ms: None,
            ..listen()
        };
        let body = payload(&[listen(), bare]);
        assert_eq!(body["listen_type"], "import");
        assert_eq!(
            body["payload"][1]["track_metadata"],
            json!({"artist_name": "Artist", "track_name": "Song",
                   "additional_info": {"media_player": "Heya"}})
        );
    }

    #[test]
    fn redacts_and_checks_tokens() {
        let token: Token = serde_json::from_str("\"hunter2\"").unwrap();
        assert_eq!(format!("{token:?}"), "Token(redacted)");
        assert!(token.usable());
        for bad in ["", "two words", "line\nbreak", &"x".repeat(129)] {
            assert!(!Token(Zeroizing::new(bad.to_owned())).usable());
        }
    }
}
