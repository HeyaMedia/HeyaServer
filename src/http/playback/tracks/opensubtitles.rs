//! Asks OpenSubtitles.com for subtitles, only when a person wants some. An
//! administrator gives the account, and all accounts of the server share its
//! allowance. No background work and no retries.
use std::{
    sync::{LazyLock, Once},
    time::{Duration, Instant, SystemTime},
};

use reqwest::{Client, RequestBuilder, StatusCode, Url, header};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{http::listen, smb};

pub(super) const NAME: &str = "opensubtitles";
pub(in crate::http) const DAY_SETTING: &str = "subtitle_downloads_day";
/// The downloads of each account in a day, until an administrator says more.
const DAY: i32 = 5;
const HOST: &str = "api.opensubtitles.com";
const MAX_ANSWER: usize = 1 << 20;
const MAX_SUBTITLE: usize = 512 << 10;
/// How long one question of a person may take, sign-in included.
const PATIENCE: Duration = Duration::from_secs(9);
/// How long the answer to a check is kept: a good one, and any other.
const ACCOUNT_KEPT: [Duration; 2] = [Duration::from_secs(300), Duration::from_secs(60)];

/// The three values with the setting and the seal that belong to each.
const PARTS: [(&str, &[u8]); 3] = [
    ("opensubtitles_key", b"opensubtitles:key"),
    ("opensubtitles_username", b"opensubtitles:username"),
    ("opensubtitles_password", b"opensubtitles:password"),
];

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .user_agent(concat!("Heya v", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .https_only(!cfg!(debug_assertions))
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .build()
        .ok()
});

/// The film or episode, by its number at TMDB or IMDb.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum Title {
    Movie {
        tmdb: u64,
    },
    Episode {
        series: u64,
        season: u32,
        episode: u32,
    },
    ImdbMovie {
        imdb: u64,
    },
    ImdbEpisode {
        series: u64,
        season: u32,
        episode: u32,
    },
}

/// Why there is no answer.
pub(super) enum Refusal {
    CredentialsRejected,
    /// Nobody offered this, or too long ago.
    Expired,
    /// Too many requests, or one is under way.
    Limited {
        retry_seconds: u64,
    },
    /// The allowance of the account is used up.
    Quota {
        retry_seconds: u64,
    },
    InvalidSubtitle,
    Unavailable,
}

/// The state of the OpenSubtitles sign-in. It never has a user name, an account
/// ID or a token.
#[derive(Clone, Default, Serialize, JsonSchema)]
pub(in crate::http) struct SubtitleAccount {
    /// An account is stored.
    pub(in crate::http) configured: bool,
    /// OpenSubtitles accepted the sign-in and answered.
    working: bool,
    /// Null when unknown.
    downloads_left: Option<u32>,
    /// Seconds until the download count starts again. Null when unknown.
    reset_seconds: Option<u64>,
    /// `credentials_rejected`, `limited` or `unavailable`. Null without an error.
    error: Option<String>,
}

/// Part of an account. It is never shown, logged or part of an address.
pub(in crate::http) struct Secret(Zeroizing<String>);

impl<'de> serde::Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        Ok(Self(Zeroizing::new(String::deserialize(input)?)))
    }
}

pub(in crate::http) struct Account {
    pub(in crate::http) key: Secret,
    pub(in crate::http) username: Secret,
    pub(in crate::http) password: Secret,
}

impl Account {
    pub(in crate::http) fn sound(&self) -> bool {
        let key = &self.key.0;
        let text = |secret: &Secret| {
            (1..=200).contains(&secret.0.len()) && !secret.0.chars().any(char::is_control)
        };
        (8..=200).contains(&key.len())
            && key.bytes().all(|c| c.is_ascii_graphic())
            && text(&self.username)
            && text(&self.password)
    }

    fn parts(&self) -> [&Secret; 3] {
        [&self.key, &self.username, &self.password]
    }

    /// Tells one account from another without holding it.
    fn digest(&self) -> Vec<u8> {
        let mut hash = Sha256::new();
        for part in self.parts() {
            hash.update((part.0.len() as u64).to_le_bytes());
            hash.update(part.0.as_bytes());
        }
        hash.finalize().to_vec()
    }

    pub(in crate::http) async fn read(pool: &PgPool) -> sqlx::Result<Option<Self>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
                .bind(PARTS.map(|(name, _)| name))
                .fetch_all(pool)
                .await?;
        if rows.len() != PARTS.len() {
            return Ok(None);
        }
        let part = |(name, scope): (&str, &[u8])| {
            let (_, sealed) = rows.iter().find(|(key, _)| key == name)?;
            let plain = smb::open(scope, sealed, "subtitle account").ok()?;
            let text = std::str::from_utf8(&plain).ok()?;
            Some(Secret(Zeroizing::new(text.to_owned())))
        };
        let [key, username, password] = PARTS.map(part);
        let (Some(key), Some(username), Some(password)) = (key, username, password) else {
            static SAID: Once = Once::new();
            SAID.call_once(|| tracing::warn!("the account for subtitles cannot be read"));
            return Ok(None);
        };
        Ok(Some(Self {
            key,
            username,
            password,
        }))
    }
}

/// Store or forget the account. The caller commits and audits.
pub(in crate::http) async fn set_account(
    conn: &mut PgConnection,
    account: Option<&Account>,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=ANY($1)")
        .bind(PARTS.map(|(name, _)| name))
        .execute(&mut *conn)
        .await?;
    let Some(account) = account else {
        return Ok(());
    };
    for ((name, scope), part) in PARTS.iter().zip(account.parts()) {
        let sealed = smb::seal(scope, part.0.as_bytes(), "subtitle account")?;
        sqlx::query("INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)")
            .bind(name)
            .bind(sealed)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

pub(in crate::http) async fn daily(pool: &PgPool) -> sqlx::Result<i32> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(DAY_SETTING)
            .fetch_optional(pool)
            .await?;
    Ok(stored.and_then(|text| text.parse().ok()).unwrap_or(DAY))
}

/// Take one download from the share of an account. `None` when it is used up.
pub(super) async fn count(pool: &PgPool, account: Uuid) -> sqlx::Result<Option<chrono::NaiveDate>> {
    let most = daily(pool).await?;
    let mut tx = pool.begin().await?;
    let day: Option<chrono::NaiveDate> = sqlx::query_scalar(
        "INSERT INTO subtitle_downloads AS d(account_id,day,downloads)
         SELECT $1,(now() AT TIME ZONE 'utc')::date,1 WHERE $2>0
         ON CONFLICT(account_id,day) DO UPDATE SET downloads=d.downloads+1
         WHERE d.downloads<$2 RETURNING day",
    )
    .bind(account)
    .bind(most)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(day) = day {
        sqlx::query("DELETE FROM subtitle_downloads WHERE account_id=$1 AND day<$2")
            .bind(account)
            .bind(day)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(day)
}

pub(super) async fn give_back(
    pool: &PgPool,
    account: Uuid,
    day: chrono::NaiveDate,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE subtitle_downloads SET downloads=greatest(0,downloads-1) WHERE account_id=$1 AND day=$2",
    )
    .bind(account)
    .bind(day)
    .execute(pool)
    .await?;
    Ok(())
}

/// One subtitle that OpenSubtitles offers.
pub(super) struct Found {
    /// Its file there.
    pub(super) file: i64,
    pub(super) release: String,
    pub(super) fingerprint: bool,
    pub(super) trusted: bool,
    pub(super) downloads: u64,
}

pub(super) struct Search<'a> {
    pub(super) identity: &'a Title,
    pub(super) moviehash: Option<&'a str>,
    /// Two letters.
    pub(super) language: &'a str,
    pub(super) hearing_impaired: bool,
    pub(super) forced: bool,
}

struct Login {
    base: String,
    token: Zeroizing<String>,
    until: Instant,
}

/// What is known of the account that is in use.
#[derive(Default)]
struct Provider {
    /// The account that all of this belongs to.
    of: Vec<u8>,
    login: Option<Login>,
    /// Until when the account counts as refused.
    rejected: Option<Instant>,
    next: Option<Instant>,
    quota: Option<Instant>,
    /// When the allowance starts again, from the last answer that said so.
    reset: Option<Instant>,
    /// The last check, so that repeated ones do not reach OpenSubtitles.
    checked: Option<(Instant, SubtitleAccount)>,
}

static PROVIDER: LazyLock<Mutex<Provider>> = LazyLock::new(Mutex::default);

/// The provider for this account. What was learnt of another one is forgotten,
/// so that a refusal of the old account does not stop the new one.
fn provider(account: &Account) -> Result<tokio::sync::MutexGuard<'static, Provider>, Refusal> {
    let mut provider = PROVIDER
        .try_lock()
        .map_err(|_| Refusal::Limited { retry_seconds: 2 })?;
    let digest = account.digest();
    if provider.of != digest {
        *provider = Provider {
            of: digest,
            ..Provider::default()
        };
    }
    Ok(provider)
}

/// A stored account gets a new chance, also when it is the same one.
pub(in crate::http) fn wake() {
    if let Ok(mut provider) = PROVIDER.try_lock() {
        *provider = Provider::default();
    }
}

/// Whether a search could work now. Nobody is asked.
pub(super) fn ready(account: &Account) -> Result<(), Refusal> {
    provider(account)?.usable()
}

pub(super) async fn search(account: &Account, search: &Search<'_>) -> Result<Vec<Found>, Refusal> {
    let mut provider = provider(account)?;
    tokio::time::timeout(PATIENCE, provider.search(account, search))
        .await
        .unwrap_or(Err(Refusal::Unavailable))
}

/// The text of a subtitle and how many downloads are left. `spent` tells
/// whether OpenSubtitles may have counted it.
pub(super) async fn fetch(
    account: &Account,
    file: i64,
    spent: &mut bool,
) -> Result<(String, Option<u32>), Refusal> {
    let mut provider = provider(account)?;
    tokio::time::timeout(PATIENCE, provider.fetch(account, file, spent))
        .await
        .unwrap_or(Err(Refusal::Unavailable))
}

/// Whether the sign-in works, and what is left of the allowance.
pub(in crate::http) async fn status(account: &Account) -> SubtitleAccount {
    let answer = match provider(account) {
        Ok(mut provider) => tokio::time::timeout(PATIENCE, provider.status(account))
            .await
            .unwrap_or_else(|_| failed("unavailable")),
        Err(_) => failed("limited"),
    };
    SubtitleAccount {
        configured: true,
        ..answer
    }
}

fn failed(code: &str) -> SubtitleAccount {
    SubtitleAccount {
        error: Some(code.into()),
        ..SubtitleAccount::default()
    }
}

/// Another address for the tests. A release has none.
fn test_address() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("HEYA_TEST_OPENSUBTITLES_URL")
        .ok()
        .filter(|address| address.starts_with("http://127.0.0.1:"))
}

fn base(host: &str) -> String {
    test_address().unwrap_or_else(|| format!("https://{host}/api/v1"))
}

/// The host that a sign-in names, if it is one of theirs.
fn named_host(answer: &Value) -> Option<&str> {
    answer["base_url"]
        .as_str()
        .filter(|host| matches!(*host, HOST | "vip-api.opensubtitles.com"))
}

/// Where a subtitle may be read from.
fn link(text: &str) -> Option<Url> {
    if let Some(address) = test_address()
        && text.starts_with(&format!("{address}/"))
    {
        return Url::parse(text).ok();
    }
    let url = Url::parse(text).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && (host == "opensubtitles.com" || host.ends_with(".opensubtitles.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn delay(until: Option<Instant>) -> Option<u64> {
    until?
        .checked_duration_since(Instant::now())
        .map(|left| left.as_secs() + 1)
}

/// Seconds from a text such as `6 hours and 12 minutes`.
fn reset_in(answer: &Value) -> u64 {
    let times: Vec<u64> = answer["reset_time"]
        .as_str()
        .unwrap_or_default()
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .take(2)
        .collect();
    match times[..] {
        [hours, minutes] => (hours.min(24) * 3_600 + minutes.min(59) * 60 + 60).min(86_400),
        _ => 3_600,
    }
}

async fn body(mut response: reqwest::Response, most: usize) -> Result<Vec<u8>, Refusal> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Refusal::Unavailable)? {
        if body.len() + chunk.len() > most {
            return Err(Refusal::InvalidSubtitle);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn post(url: &str, body: &Value) -> Result<RequestBuilder, Refusal> {
    let client = CLIENT.as_ref().ok_or(Refusal::Unavailable)?;
    Ok(client
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.to_string()))
}

fn with_key(request: RequestBuilder, account: &Account) -> Result<RequestBuilder, Refusal> {
    let mut value =
        header::HeaderValue::from_str(&account.key.0).map_err(|_| Refusal::CredentialsRejected)?;
    value.set_sensitive(true);
    Ok(request.header("Api-Key", value))
}

/// How long a refusal holds. The second kind can also come from a protection
/// against too many requests, so it ends sooner.
fn refused(status: StatusCode, login: bool) -> Option<Duration> {
    match status {
        StatusCode::FORBIDDEN => Some(Duration::from_secs(3_600)),
        _ if login => Some(Duration::from_secs(6 * 3_600)),
        // The sign-in ran out. The next question signs in again.
        _ => None,
    }
}

impl Provider {
    fn usable(&self) -> Result<(), Refusal> {
        if delay(self.rejected).is_some() {
            return Err(Refusal::CredentialsRejected);
        }
        match delay(self.quota) {
            Some(retry_seconds) => Err(Refusal::Quota { retry_seconds }),
            None => Ok(()),
        }
    }

    fn rested(&self) -> Result<(), Refusal> {
        match delay(self.next) {
            Some(retry_seconds) => Err(Refusal::Limited { retry_seconds }),
            None => Ok(()),
        }
    }

    /// One request. `spent` turns false when the service surely did nothing.
    async fn call(
        &mut self,
        request: RequestBuilder,
        login: bool,
        spent: &mut bool,
    ) -> Result<Value, Refusal> {
        self.next = Some(Instant::now() + Duration::from_secs(1));
        let response = request.send().await.map_err(|error| {
            *spent &= !error.is_connect();
            Refusal::Unavailable
        })?;
        let status = response.status();
        *spent &= !status.is_client_error();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_seconds = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after)
                .unwrap_or(60)
                .clamp(1, 86_400);
            self.next = Some(Instant::now() + Duration::from_secs(retry_seconds));
            return Err(Refusal::Limited { retry_seconds });
        }
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            self.login = None;
            let Some(wait) = refused(status, login) else {
                return Err(Refusal::Unavailable);
            };
            self.rejected = Some(Instant::now() + wait);
            return Err(Refusal::CredentialsRejected);
        }
        let data = body(response, MAX_ANSWER)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        if status == StatusCode::NOT_ACCEPTABLE {
            let retry_seconds = reset_in(&serde_json::from_slice(&data).unwrap_or_default());
            self.quota = Some(Instant::now() + Duration::from_secs(retry_seconds));
            return Err(Refusal::Quota { retry_seconds });
        }
        if !status.is_success() {
            return Err(Refusal::Unavailable);
        }
        serde_json::from_slice(&data).map_err(|_| Refusal::Unavailable)
    }

    /// Signs in, unless the kept sign-in still holds.
    async fn login(&mut self, account: &Account) -> Result<(), Refusal> {
        if self
            .login
            .as_ref()
            .is_some_and(|login| login.until > Instant::now())
        {
            return Ok(());
        }
        let request = post(
            &format!("{}/login", base(HOST)),
            &json!({"username": *account.username.0, "password": *account.password.0}),
        )?;
        let answer = self
            .call(with_key(request, account)?, true, &mut false)
            .await?;
        let host = named_host(&answer).ok_or(Refusal::Unavailable)?;
        let token = answer["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .ok_or(Refusal::Unavailable)?;
        self.login = Some(Login {
            base: base(host),
            token: Zeroizing::new(token.to_owned()),
            until: Instant::now() + Duration::from_secs(8 * 3_600),
        });
        Ok(())
    }

    /// A request to this path in the name of the account.
    fn signed(
        &self,
        account: &Account,
        make: impl FnOnce(&str) -> Result<RequestBuilder, Refusal>,
    ) -> Result<RequestBuilder, Refusal> {
        let login = self.login.as_ref().ok_or(Refusal::Unavailable)?;
        Ok(with_key(make(&login.base)?, account)?.bearer_auth(&*login.token))
    }

    async fn status(&mut self, account: &Account) -> SubtitleAccount {
        let kept = self
            .checked
            .as_ref()
            .filter(|(at, answer)| at.elapsed() < ACCOUNT_KEPT[usize::from(!answer.working)])
            .map(|(_, answer)| answer.clone());
        let mut answer = match kept {
            Some(answer) => answer,
            None => {
                let answer = match self.left(account).await {
                    Ok(downloads_left) => SubtitleAccount {
                        working: true,
                        downloads_left,
                        ..SubtitleAccount::default()
                    },
                    // Our own pacing is not an answer to keep.
                    Err(Refusal::Limited { .. }) => return failed("limited"),
                    Err(Refusal::CredentialsRejected) => failed("credentials_rejected"),
                    Err(_) => failed("unavailable"),
                };
                self.checked = Some((Instant::now(), answer.clone()));
                answer
            }
        };
        if delay(self.quota).is_some() {
            answer.downloads_left = Some(0);
        }
        answer.reset_seconds = delay(self.quota).or_else(|| delay(self.reset));
        answer
    }

    async fn left(&mut self, account: &Account) -> Result<Option<u32>, Refusal> {
        self.rested()?;
        self.login(account).await?;
        let request = self.signed(account, |base| {
            let client = CLIENT.as_ref().ok_or(Refusal::Unavailable)?;
            Ok(client.get(format!("{base}/infos/user")))
        })?;
        let answer = self.call(request, false, &mut false).await?;
        // An administrator may ask while the account counts as refused.
        self.rejected = None;
        let data = &answer["data"];
        if data["reset_time"].is_string() {
            self.reset = Some(Instant::now() + Duration::from_secs(reset_in(data)));
        }
        Ok(small(&data["remaining_downloads"]))
    }

    async fn search(
        &mut self,
        account: &Account,
        search: &Search<'_>,
    ) -> Result<Vec<Found>, Refusal> {
        self.usable()?;
        self.rested()?;
        self.login(account).await?;
        let query = query(search).ok_or(Refusal::Unavailable)?;
        let request = self.signed(account, |base| {
            let client = CLIENT.as_ref().ok_or(Refusal::Unavailable)?;
            let url = Url::parse_with_params(&format!("{base}/subtitles"), &query)
                .map_err(|_| Refusal::Unavailable)?;
            Ok(client.get(url))
        })?;
        let answer = self.call(request, false, &mut false).await?;
        found(&answer, search).ok_or(Refusal::Unavailable)
    }

    async fn fetch(
        &mut self,
        account: &Account,
        file: i64,
        spent: &mut bool,
    ) -> Result<(String, Option<u32>), Refusal> {
        self.usable()?;
        self.rested()?;
        self.login(account).await?;
        let request = self.signed(account, |base| {
            post(
                &format!("{base}/download"),
                &json!({"file_id": file, "sub_format": "srt"}),
            )
        })?;
        // From here on it can have been counted, also when the answer is lost.
        *spent = true;
        let answer = self.call(request, false, spent).await?;
        let remaining = small(&answer["remaining"]);
        if answer["reset_time"].is_string() {
            self.reset = Some(Instant::now() + Duration::from_secs(reset_in(&answer)));
        }
        // The kept check counted one download more.
        self.checked = None;
        if remaining == Some(0) {
            self.quota = Some(Instant::now() + Duration::from_secs(reset_in(&answer)));
        }
        let url = answer["link"]
            .as_str()
            .and_then(link)
            .ok_or(Refusal::InvalidSubtitle)?;
        let text = String::from_utf8(read(url).await?).map_err(|_| Refusal::InvalidSubtitle)?;
        if text.contains('\0') || !text.contains(" --> ") || text.starts_with("PK") {
            return Err(Refusal::InvalidSubtitle);
        }
        Ok((text, remaining))
    }
}

/// The link works by itself, so it gets neither the key nor the sign-in.
async fn read(url: Url) -> Result<Vec<u8>, Refusal> {
    if url.scheme() == "https" {
        return listen::direct(&url, MAX_SUBTITLE)
            .await
            .ok_or(Refusal::Unavailable);
    }
    let client = CLIENT.as_ref().ok_or(Refusal::Unavailable)?;
    let response = client.get(url).send().await;
    let response = response.map_err(|_| Refusal::Unavailable)?;
    if !response.status().is_success() {
        return Err(Refusal::Unavailable);
    }
    body(response, MAX_SUBTITLE).await
}

/// Seconds, or a date.
fn retry_after(text: &str) -> Option<u64> {
    text.trim().parse().ok().or_else(|| {
        let date = chrono::DateTime::parse_from_rfc2822(text.trim()).ok()?;
        let left = SystemTime::from(date).duration_since(SystemTime::now());
        left.ok().map(|left| left.as_secs() + 1)
    })
}

fn small(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|value| value.try_into().ok())
}

/// The film or episode as a question and as each answer has to name it.
fn title(identity: &Title) -> Option<(&'static str, Vec<(&'static str, u64)>)> {
    let (kind, fields) = match *identity {
        Title::Movie { tmdb } => ("Movie", vec![("tmdb_id", tmdb)]),
        Title::ImdbMovie { imdb } => ("Movie", vec![("imdb_id", imdb)]),
        Title::Episode {
            series,
            season,
            episode,
        } => (
            "Episode",
            vec![
                ("parent_tmdb_id", series),
                ("season_number", season.into()),
                ("episode_number", episode.into()),
            ],
        ),
        Title::ImdbEpisode {
            series,
            season,
            episode,
        } => (
            "Episode",
            vec![
                ("parent_imdb_id", series),
                ("season_number", season.into()),
                ("episode_number", episode.into()),
            ],
        ),
    };
    let sound = fields
        .iter()
        .all(|(name, number)| *number > 0 || *name == "season_number");
    sound.then_some((kind, fields))
}

fn query(search: &Search) -> Option<Vec<(&'static str, String)>> {
    let flag = |on| if on { "only" } else { "exclude" }.to_owned();
    let (kind, fields) = title(search.identity)?;
    let mut query = vec![
        ("languages", search.language.to_owned()),
        ("hearing_impaired", flag(search.hearing_impaired)),
        ("foreign_parts_only", flag(search.forced)),
        ("ai_translated", "exclude".into()),
        ("machine_translated", "exclude".into()),
        ("type", kind.to_lowercase()),
    ];
    query.extend(fields.iter().map(|(name, id)| (*name, id.to_string())));
    query.extend(search.moviehash.map(|hash| ("moviehash", hash.to_owned())));
    Some(query)
}

/// The offers that are surely for this title, the best first.
fn found(answer: &Value, search: &Search) -> Option<Vec<Found>> {
    let (kind, fields) = title(search.identity)?;
    let mut found: Vec<Found> = answer["data"]
        .as_array()?
        .iter()
        .take(50)
        .filter_map(|row| {
            let about = &row["attributes"];
            let title = &about["feature_details"];
            let files = about["files"].as_array().filter(|files| files.len() == 1)?;
            let fits = title["feature_type"] == kind
                && fields.iter().all(|(name, id)| title[*name] == *id)
                && about["language"] == search.language
                && about["hearing_impaired"] == search.hearing_impaired
                && about["foreign_parts_only"] == search.forced;
            fits.then_some(())?;
            Some(Found {
                file: files[0]["file_id"].as_i64().filter(|id| *id > 0)?,
                release: about["release"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| c.is_alphanumeric() || " ._-()".contains(*c))
                    .take(72)
                    .collect(),
                fingerprint: search.moviehash.is_some() && about["moviehash_match"] == true,
                trusted: about["from_trusted"] == true,
                downloads: about["download_count"].as_u64().unwrap_or_default(),
            })
        })
        .collect();
    found.sort_by_key(|one| std::cmp::Reverse((one.fingerprint, one.trusted, one.downloads)));
    found.truncate(12);
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(password: &str) -> Account {
        let secret = |text: &str| Secret(Zeroizing::new(text.into()));
        Account {
            key: secret("0123456789abcdef"),
            username: secret("somebody"),
            password: secret(password),
        }
    }

    #[test]
    fn links_lead_to_opensubtitles_only() {
        for good in [
            "https://www.opensubtitles.com/download/ABC/subfile/a.srt",
            "https://dl.opensubtitles.com/a.srt",
        ] {
            assert!(link(good).is_some(), "{good}");
        }
        for bad in [
            "http://www.opensubtitles.com/a.srt",
            "https://www.opensubtitles.com.example.org/a.srt",
            "https://fakeopensubtitles.com/a.srt",
            "https://www.opensubtitles.com:8443/a.srt",
            "https://user:pass@www.opensubtitles.com/a.srt",
            "https://www.opensubtitles.com/a.srt#part",
            "http://127.0.0.1:80/a.srt",
            "/download/a.srt",
        ] {
            assert!(link(bad).is_none(), "{bad}");
        }
        let host = |host: &str| named_host(&json!({ "base_url": host })).is_some();
        assert!(host(HOST) && host("vip-api.opensubtitles.com"));
        assert!(!host("www.opensubtitles.com") && !host("api.opensubtitles.com.example.org"));
    }

    #[test]
    fn what_was_learnt_of_one_account_does_not_hold_for_another() {
        assert!(account("one").sound() && !account("").sound() && !account("a\nb").sound());
        let (old, new) = (account("old"), account("new"));
        let hour = Duration::from_secs(3_600);
        provider(&old).ok().unwrap().rejected = Some(Instant::now() + hour);
        assert!(matches!(ready(&old), Err(Refusal::CredentialsRejected)));
        assert!(ready(&new).is_ok());
        // Going back is a new chance too, and a refusal ends by itself.
        assert!(ready(&old).is_ok());
        provider(&old).ok().unwrap().rejected = Some(Instant::now());
        assert!(ready(&old).is_ok());
        assert_eq!(refused(StatusCode::FORBIDDEN, true), Some(hour));
        assert_eq!(refused(StatusCode::FORBIDDEN, false), Some(hour));
        assert_eq!(refused(StatusCode::UNAUTHORIZED, true), Some(6 * hour));
        assert_eq!(refused(StatusCode::UNAUTHORIZED, false), None);
    }

    #[test]
    fn only_offers_for_the_very_title_count() {
        let identity = Title::Episode {
            series: 5,
            season: 0,
            episode: 3,
        };
        let search = Search {
            identity: &identity,
            moviehash: Some("0123456789abcdef"),
            language: "en",
            hearing_impaired: false,
            forced: false,
        };
        let row = |file: i64, episode: u32, language: &str, matched: bool| {
            json!({"attributes": {"language": language, "hearing_impaired": false,
                "foreign_parts_only": false, "release": "A.Show/<b>", "moviehash_match": matched,
                "download_count": file, "files": [{"file_id": file}],
                "feature_details": {"feature_type": "Episode", "parent_tmdb_id": 5,
                    "season_number": 0, "episode_number": episode}}})
        };
        let mut two = row(9, 3, "en", true);
        two["attributes"]["files"] = json!([{"file_id": 1}, {"file_id": 2}]);
        let answer = json!({"data": [row(1, 3, "en", false), row(2, 4, "en", true),
            row(3, 3, "da", true), row(4, 3, "en", true), row(0, 3, "en", true), two]});
        let files: Vec<i64> = found(&answer, &search)
            .unwrap()
            .iter()
            .map(|one| one.file)
            .collect();
        assert_eq!(files, [4, 1]);
        assert_eq!(found(&answer, &search).unwrap()[0].release, "A.Showb");
        assert!(found(&json!({}), &search).is_none());
        let query = query(&search).unwrap();
        assert!(query.contains(&("season_number", "0".into())));
        let nothing = Title::Movie { tmdb: 0 };
        assert!(title(&nothing).is_none());
    }

    #[test]
    fn times_that_the_service_gives() {
        let reset = |text: &str| reset_in(&json!({ "reset_time": text }));
        assert_eq!(reset("6 hours and 12 minutes"), 6 * 3_600 + 12 * 60 + 60);
        assert_eq!(reset("soon"), 3_600);
        assert_eq!(reset("99 hours and 99 minutes"), 86_400);
        assert_eq!(retry_after(" 12 "), Some(12));
        assert_eq!(retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(retry_after("later"), None);
    }
}
