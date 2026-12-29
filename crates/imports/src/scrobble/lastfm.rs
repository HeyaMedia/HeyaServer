//! Completed songs, the song that plays now and loved songs are sent to the
//! account's Last.fm profile. The server's API key and secret are entered by an
//! administrator. They and each account's session key are sealed and write-only.
//! `play_events.lastfm_sent_at` is null while a listen waits.
use std::collections::{BTreeMap, HashMap};

use md5::{Digest, Md5};

use super::*;

const APP_KEY: &str = "lastfm_api_key";
const APP_SECRET: &str = "lastfm_secret";
const APP_SCOPE: &[u8] = b"lastfm-application";
pub(super) const SESSION: &str = "lastfm_session";
const SCHEME: &str = "lastfm_session_scheme";
const USER: &str = "lastfm_user";
const SINCE: &str = "lastfm_since";
const LAST_SENT: &str = "lastfm_last_sent";
const ERROR: &str = "lastfm_error";
pub(super) const LOVES: &str = "lastfm_loves";
pub(super) const LOVE: &str = "lastfm_love:";
const STATE: &[&str] = &[SCHEME, USER, SINCE, LAST_SENT, ERROR, LOVES];
/// The most listens that one `track.scrobble` accepts.
const SCROBBLES: i64 = 50;

static API: LazyLock<String> = LazyLock::new(|| {
    std::env::var("HEYA_LASTFM_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://ws.audioscrobbler.com/2.0/".into())
});

/// The application that the administrator registered with Last.fm.
pub(super) struct App {
    key: Token,
    secret: Token,
}

fn scope(account: Uuid) -> Vec<u8> {
    [b"lastfm:".as_slice(), account.as_bytes()].concat()
}

fn unseal(scope: &[u8], sealed: &str, what: &str) -> Result<Token> {
    let plain = smb::open(scope, sealed, what)?;
    Ok(Token(Zeroizing::new(String::from_utf8(plain.to_vec())?)))
}

pub(super) async fn app(pool: &PgPool) -> Result<Option<App>> {
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
            .bind([APP_KEY, APP_SECRET])
            .fetch_all(pool)
            .await?;
    let value = |name| {
        stored
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let (Some(key), Some(secret)) = (value(APP_KEY), value(APP_SECRET)) else {
        return Ok(None);
    };
    Ok(Some(App {
        key: unseal(APP_SCOPE, key, "Last.fm API key")?,
        secret: unseal(APP_SCOPE, secret, "Last.fm secret")?,
    }))
}

pub async fn configured(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT count(*)=2 FROM config WHERE account_id IS NULL AND key=ANY($1)")
        .bind([APP_KEY, APP_SECRET])
        .fetch_one(pool)
        .await
}

/// Store or forget the server's API key and secret. The caller commits and audits.
pub async fn set_app(conn: &mut PgConnection, keys: Option<(&Token, &Token)>) -> Result<()> {
    match keys {
        Some((key, secret)) => {
            for (name, value) in [(APP_KEY, key), (APP_SECRET, secret)] {
                let sealed = smb::seal(APP_SCOPE, value.0.as_bytes(), "Last.fm API key")?;
                sqlx::query(
                    "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
                     ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
                )
                .bind(name)
                .bind(sealed)
                .execute(&mut *conn)
                .await?;
            }
        }
        None => {
            sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=ANY($1)")
                .bind([APP_KEY, APP_SECRET])
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

impl Token {
    /// An API key or secret: 32 hexadecimal characters at Last.fm.
    pub fn application(&self) -> bool {
        (8..=64).contains(&self.0.len()) && self.0.bytes().all(|b| b.is_ascii_alphanumeric())
    }
}

/// `api_sig`: the MD5 of every name and value in name order, then the secret.
fn signature(params: &BTreeMap<String, String>, secret: &str) -> String {
    let mut hash = Md5::new();
    for (name, value) in params {
        hash.update(name.as_bytes());
        hash.update(value.as_bytes());
    }
    hash.update(secret.as_bytes());
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One signed call. Everything travels in the body, so no address holds a key.
pub(super) async fn call(
    app: &App,
    method: &str,
    mut params: BTreeMap<String, String>,
) -> Result<Value, Failure> {
    let client = CLIENT.as_ref().ok_or(Failure::Later(None))?;
    params.insert("method".into(), method.into());
    params.insert("api_key".into(), app.key.0.to_string());
    let signature = signature(&params, &app.secret.0);
    params.insert("api_sig".into(), signature);
    params.insert("format".into(), "json".into());
    let mut response = client
        .post(API.as_str())
        .form(&params)
        .send()
        .await
        .map_err(|_| Failure::Later(None))?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Later(None))? {
        if body.len() + chunk.len() > 8 << 20 {
            return Err(Failure::Later(None));
        }
        body.extend_from_slice(&chunk);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| Failure::Later(None))?;
    match body["error"].as_i64() {
        None if status == 200 => Ok(body),
        // The session or the token is not valid.
        Some(4 | 9 | 14 | 15) => Err(Failure::Refused),
        Some(6 | 7) => Err(Failure::Rejected),
        Some(29) => Err(Failure::Later(Some(Duration::from_secs(60)))),
        _ => Err(Failure::Later(None)),
    }
}

/// The address at which the listener allows this server, and the request token.
pub async fn authorize(pool: &PgPool) -> Result<Option<Result<(String, String), Failure>>> {
    let Some(app) = app(pool).await? else {
        return Ok(None);
    };
    Ok(Some(
        call(&app, "auth.getToken", BTreeMap::new())
            .await
            .and_then(|answer| {
                let token = answer["token"].as_str().ok_or(Failure::Later(None))?;
                let mut url = reqwest::Url::parse("https://www.last.fm/api/auth/")
                    .map_err(|_| Failure::Later(None))?;
                url.query_pairs_mut()
                    .append_pair("api_key", &app.key.0)
                    .append_pair("token", token);
                Ok((url.into(), token.to_owned()))
            }),
    ))
}

/// Exchange an allowed request token for a session and store it. A new
/// connection starts now; the same Last.fm user keeps the listens that wait.
pub async fn connect(
    pool: &PgPool,
    account: Uuid,
    token: &str,
) -> Result<Option<Result<(), Failure>>> {
    let Some(app) = app(pool).await? else {
        return Ok(None);
    };
    let answer = call(
        &app,
        "auth.getSession",
        BTreeMap::from([("token".into(), token.into())]),
    )
    .await;
    let answer = match answer {
        Ok(answer) => answer,
        Err(failure) => return Ok(Some(Err(failure))),
    };
    let (Some(user), Some(session)) = (
        answer["session"]["name"].as_str(),
        answer["session"]["key"].as_str(),
    ) else {
        return Ok(Some(Err(Failure::Later(None))));
    };
    let sealed = smb::seal(&scope(account), session.as_bytes(), "Last.fm session")?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    let connected: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$2)
           AND EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$3 AND value=$4)",
    )
    .bind(account)
    .bind(SESSION)
    .bind(USER)
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;
    if !connected {
        forget(&mut tx, account, &[LAST_SENT]).await?;
        sqlx::query(
            "UPDATE play_events SET lastfm_sent_at=clock_timestamp()
             WHERE account_id=$1 AND completed AND lastfm_sent_at IS NULL",
        )
        .bind(account)
        .execute(&mut *tx)
        .await?;
        put(&mut tx, account, SINCE, &now()).await?;
        forget_loves(&mut tx, account, LOVE).await?;
        put(&mut tx, account, LOVES, "true").await?;
    }
    put(&mut tx, account, SESSION, &sealed).await?;
    put(&mut tx, account, SCHEME, smb::SCHEME).await?;
    put(&mut tx, account, USER, user).await?;
    forget(&mut tx, account, &[ERROR]).await?;
    enqueue(pool, &mut tx, account).await?;
    tx.commit().await?;
    Ok(Some(Ok(())))
}

pub async fn disconnect(pool: &PgPool, account: Uuid) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    forget(&mut tx, account, &[SESSION]).await?;
    forget(&mut tx, account, STATE).await?;
    forget_loves(&mut tx, account, LOVE).await?;
    tx.commit().await
}

/// Turn the sending of loved songs on or off. Off also drops what waits.
pub async fn set_loves(pool: &PgPool, account: Uuid, on: bool) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let connected: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2 FOR UPDATE")
            .bind(account)
            .bind(SESSION)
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
#[schemars(rename = "LastFmScrobbling")]
pub struct Connection {
    user_name: String,
    /// Songs completed after this time are sent.
    since: DateTime<Utc>,
    last_sent_at: Option<DateTime<Utc>>,
    /// Completed songs that are not sent yet.
    waiting: i64,
    /// Last.fm refused the session. Listens wait until the account connects again.
    refused: bool,
    /// Whether loved and unloved songs are sent.
    loves: bool,
}

async fn stored(pool: &PgPool, account: Uuid) -> sqlx::Result<HashMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id=$1 AND key LIKE 'lastfm%'")
            .bind(account)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn status(pool: &PgPool, account: Uuid) -> sqlx::Result<Option<Connection>> {
    let stored = stored(pool, account).await?;
    let time = |name| {
        stored
            .get(name)
            .and_then(|v| v.parse::<DateTime<Utc>>().ok())
    };
    let (Some(user_name), Some(since)) = (stored.get(USER), time(SINCE)) else {
        return Ok(None);
    };
    let waiting = sqlx::query_scalar(
        "SELECT count(*) FROM play_events p JOIN entities t ON t.id=p.entity_id
         WHERE p.account_id=$1 AND p.completed AND p.lastfm_sent_at IS NULL AND t.kind='track'",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    Ok(Some(Connection {
        user_name: user_name.clone(),
        since,
        last_sent_at: time(LAST_SENT),
        waiting,
        refused: stored.get(ERROR).is_some_and(|error| error == REFUSED),
        loves: stored.get(LOVES).is_some_and(|loves| loves == "true"),
    }))
}

/// The Last.fm user that the account connected, when the server has keys.
pub(super) async fn user(pool: &PgPool, account: Uuid) -> Result<Option<String>> {
    let mut stored = stored(pool, account).await?;
    if !stored.contains_key(SESSION) || !configured(pool).await? {
        return Ok(None);
    }
    Ok(stored.remove(USER))
}

pub(super) struct Recent {
    pub(super) total: Option<u64>,
    pub(super) listens: Vec<history::Entry>,
}

/// One page of the user's listens before a time, newest first.
pub(super) async fn recent(pool: &PgPool, user: &str, before: i64) -> Result<Recent> {
    let app = app(pool).await?.ok_or(history::Stop("not_connected"))?;
    let params = BTreeMap::from([
        ("user".into(), user.to_owned()),
        ("limit".into(), "200".into()),
        ("to".into(), before.to_string()),
    ]);
    let mut failures = 0;
    let answer = loop {
        match call(&app, "user.getRecentTracks", params.clone()).await {
            Ok(answer) => break answer,
            Err(Failure::Later(wait)) if failures < 4 => {
                failures += 1;
                tokio::time::sleep(wait.unwrap_or(Duration::from_secs(5))).await;
            }
            Err(Failure::Refused) => return Err(history::Stop("token_refused").into()),
            Err(_) => return Err(history::Stop("service_unavailable").into()),
        }
    };
    let recent = &answer["recenttracks"];
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let listens = recent["track"]
        .as_array()
        .context("no listens in the answer")?
        .iter()
        // The song that plays now is no listen yet, and has no time.
        .filter(|track| track["@attr"]["nowplaying"] != "true")
        .map(|track| {
            let at = track["date"]["uts"].as_str().and_then(|at| at.parse().ok());
            let heard = || {
                Some(history::Heard {
                    at: DateTime::from_timestamp(at?, 0)?,
                    artist: text(&track["artist"]["#text"])?,
                    title: text(&track["name"])?,
                    album: text(&track["album"]["#text"]),
                    recording: track["mbid"].as_str().and_then(tag_mbid),
                    duration_ms: None,
                })
            };
            history::Entry {
                at,
                key: track.to_string(),
                heard: heard(),
            }
        })
        .collect();
    Ok(Recent {
        total: recent["@attr"]["total"]
            .as_str()
            .and_then(|total| total.parse().ok()),
        listens,
    })
}

/// The session of a connected account that Last.fm has not refused.
async fn session(pool: &PgPool, account: Uuid) -> Result<Option<(App, String, Token)>> {
    let stored = stored(pool, account).await?;
    let Some(sealed) = stored.get(SESSION) else {
        return Ok(None);
    };
    if stored.get(ERROR).is_some_and(|error| error == REFUSED) {
        return Ok(None);
    }
    let Some(app) = app(pool).await? else {
        return Ok(None);
    };
    let session = unseal(&scope(account), sealed, "Last.fm session")?;
    Ok(Some((app, sealed.clone(), session)))
}

/// State changes of a send apply only while the account holds the same session.
async fn current(conn: &mut PgConnection, account: Uuid, sealed: &str) -> sqlx::Result<bool> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key=$2 FOR UPDATE")
            .bind(account)
            .bind(SESSION)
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
    sqlx::query("UPDATE play_events SET lastfm_sent_at=clock_timestamp() WHERE id=ANY($1)")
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

/// The names of one song, as `track.scrobble` and `updateNowPlaying` take them.
/// Nothing else leaves the server.
fn names(params: &mut BTreeMap<String, String>, listen: &Listen, suffix: &str) {
    let mut put = |name: &str, value: String| {
        params.insert(format!("{name}{suffix}"), value);
    };
    put("artist", listen.artist.clone().unwrap_or_default());
    put("track", listen.track.clone());
    if let Some(release) = &listen.release {
        put("album", release.clone());
    }
    if let Some(ms) = listen.duration_ms.filter(|ms| *ms >= 1000) {
        put("duration", (ms / 1000).to_string());
    }
    if let Some(id) = listen.recording.as_deref().and_then(tag_mbid) {
        put("mbid", id.to_string());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "lastfm_scrobble")]
pub struct LastFmScrobble {
    account: Uuid,
}

pub struct Sender(pub PgPool);

impl Worker<LastFmScrobble> for Sender {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<LastFmScrobble>) -> WorkerTimeout {
        WorkerTimeout::After(Duration::from_secs(90))
    }

    async fn work(&self, _: WorkContext, job: Job<LastFmScrobble>) -> Result<WorkOutcome> {
        send(&self.0, job.args.account).await
    }
}

/// Decide what a failed call means for the job.
async fn stop(pool: &PgPool, account: Uuid, sealed: &str, failure: Failure) -> Result<WorkOutcome> {
    if failure == Failure::Refused {
        note(pool, account, sealed, REFUSED).await?;
        return Ok(WorkOutcome::Complete);
    }
    note(pool, account, sealed, "service_unavailable").await?;
    match failure {
        Failure::Later(Some(wait)) => Ok(WorkOutcome::Snooze(wait)),
        _ => bail!("Last.fm is unavailable"),
    }
}

/// Send the waiting loves, then one batch of listens.
async fn send(pool: &PgPool, account: Uuid) -> Result<WorkOutcome> {
    let Some((app, sealed, session)) = session(pool, account).await? else {
        return Ok(WorkOutcome::Complete);
    };
    let waiting: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT c.key,c.value,t.display_title,
                -- As the plays of the song name them.
                coalesce((SELECT string_agg(a.display_title,', ' ORDER BY a.sort_title,a.id)
                          FROM item_credits p JOIN entities a ON a.id=p.artist_id
                          WHERE p.credit_type='artist' AND p.entity_id=t.id AND p.role='performer'),ar.display_title)
         FROM config c
         LEFT JOIN entities t ON t.id::text=substr(c.key,length($2)+1)
         LEFT JOIN entities al ON al.id=t.parent_id
         LEFT JOIN entities ar ON ar.id=al.parent_id
         WHERE c.account_id=$1 AND starts_with(c.key,$2)
         ORDER BY c.updated_at,c.key LIMIT $3",
    )
    .bind(account)
    .bind(LOVE)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let more_loves = waiting.len() as i64 == BATCH;
    for (key, score, track, artist) in waiting {
        if let (Some(track), Some(artist)) = (track, artist) {
            let method = if score == "1" {
                "track.love"
            } else {
                "track.unlove"
            };
            let params = BTreeMap::from([
                ("sk".into(), session.0.to_string()),
                ("track".into(), track),
                ("artist".into(), artist),
            ]);
            match call(&app, method, params).await {
                Ok(_) => {}
                Err(Failure::Rejected) => note(pool, account, &sealed, "love_rejected").await?,
                Err(failure) => return stop(pool, account, &sealed, failure).await,
            }
        }
        sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=$2 AND value=$3")
            .bind(account)
            .bind(key)
            .bind(score)
            .execute(pool)
            .await?;
    }
    let (listens, unnamed): (Vec<_>, Vec<_>) =
        super::waiting(pool, account, "lastfm_sent_at", SCROBBLES)
            .await?
            .into_iter()
            .partition(|listen| listen.artist.is_some());
    if !unnamed.is_empty() {
        settle(pool, account, &sealed, &unnamed, false).await?;
    }
    let mut batches: Vec<&[Listen]> = Vec::new();
    if !listens.is_empty() {
        batches.push(&listens);
    }
    while let Some(batch) = batches.pop() {
        let mut params = BTreeMap::from([("sk".into(), session.0.to_string())]);
        for (index, listen) in batch.iter().enumerate() {
            let suffix = format!("[{index}]");
            names(&mut params, listen, &suffix);
            params.insert(
                format!("timestamp{suffix}"),
                listen.started_at.timestamp().to_string(),
            );
        }
        match call(&app, "track.scrobble", params).await {
            Ok(_) => settle(pool, account, &sealed, batch, true).await?,
            Err(Failure::Rejected) if batch.len() > 1 => {
                let (first, rest) = batch.split_at(batch.len() / 2);
                batches.extend([rest, first]);
            }
            Err(Failure::Rejected) => settle(pool, account, &sealed, batch, false).await?,
            Err(failure) => return stop(pool, account, &sealed, failure).await,
        }
    }
    let more: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM play_events p JOIN entities t ON t.id=p.entity_id
         WHERE p.account_id=$1 AND p.completed AND p.lastfm_sent_at IS NULL AND t.kind='track')",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    Ok(if more || more_loves {
        WorkOutcome::Snooze(Duration::from_secs(1))
    } else {
        WorkOutcome::Complete
    })
}

/// Tell Last.fm which song started. A lost call is not repeated.
pub fn now_playing(pool: PgPool, account: Uuid, track: Uuid) {
    if crate::runtime::development() {
        return;
    }
    tokio::spawn(async move {
        let outcome: Result<()> = async {
            let Some((app, _, session)) = session(&pool, account).await? else {
                return Ok(());
            };
            let Some(listen) = super::song(&pool, track).await? else {
                return Ok(());
            };
            if listen.artist.is_some() {
                let mut params = BTreeMap::from([("sk".into(), session.0.to_string())]);
                names(&mut params, &listen, "");
                if let Err(failure) = call(&app, "track.updateNowPlaying", params).await {
                    tracing::debug!(target: "heya::scrobble::lastfm", ?failure, "Last.fm did not take the current song");
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = outcome {
            tracing::warn!(target: "heya::scrobble::lastfm", %error, "could not tell Last.fm the current song");
        }
    });
}

pub(super) async fn enqueue(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
) -> Result<()> {
    let connected: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM config WHERE account_id=$1 AND key=$2)")
            .bind(account)
            .bind(SESSION)
            .fetch_one(&mut **tx)
            .await?;
    if connected {
        Client::builder(pool.clone())
            .build()?
            .insert(LastFmScrobble { account })
            .opts(options())
            .tx(tx)
            .await?;
    }
    Ok(())
}

pub(super) async fn sweep(pool: &PgPool) -> Result<()> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.account_id FROM config c
         WHERE c.key=$1 AND c.account_id IS NOT NULL
           AND (SELECT count(*) FROM config a WHERE a.account_id IS NULL AND a.key=ANY($5))=2
           AND NOT EXISTS (SELECT FROM config e WHERE e.account_id=c.account_id AND e.key=$2 AND e.value=$3)
           AND (EXISTS (SELECT FROM play_events p JOIN entities t ON t.id=p.entity_id
               WHERE p.account_id=c.account_id AND p.completed AND p.lastfm_sent_at IS NULL
                 AND t.kind='track')
             OR EXISTS (SELECT FROM config l WHERE l.account_id=c.account_id AND starts_with(l.key,$4)))",
    )
    .bind(SESSION)
    .bind(ERROR)
    .bind(REFUSED)
    .bind(LOVE)
    .bind([APP_KEY, APP_SECRET])
    .fetch_all(pool)
    .await?;
    let client = Client::builder(pool.clone()).build()?;
    for account in accounts {
        client
            .insert(LastFmScrobble { account })
            .opts(options())
            .await?;
    }
    Ok(())
}
