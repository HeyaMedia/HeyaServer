//! Lyrics in another language. A translator is asked only when somebody wants
//! it, gets the words of the song and nothing else, and is asked once for each
//! text. An administrator gives the keys; without one nothing is asked.

use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::smb;

const TIMEOUT: Duration = Duration::from_secs(20);
/// How long an answer to a person waits for a translation.
const PATIENCE: Duration = Duration::from_secs(4);
const MAX_LINES: usize = 4_096;
/// More than any song has.
const MAX_CHARACTERS: usize = 20_000;
const MAX_RESPONSE: usize = 4 << 20;
/// Both services give 500,000 a month. The rest is for what they count otherwise.
pub(in crate::http) const MONTH: i64 = 450_000;
/// Some fifteen songs for each account.
pub(in crate::http) const DAY: i64 = 20_000;
pub(in crate::http) const ORDER_SETTING: &str = "translators";
pub(in crate::http) const MONTH_SETTING: &str = "translation_month";
pub(in crate::http) const DAY_SETTING: &str = "translation_day";

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .timeout(TIMEOUT)
        .user_agent(concat!("Heya/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::http) enum Maker {
    Deepl,
    Google,
}

/// An API key. It is never shown, logged or part of an address.
pub(in crate::http) struct Secret(Zeroizing<String>);

impl<'de> serde::Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        Ok(Self(Zeroizing::new(String::deserialize(input)?)))
    }
}

impl Secret {
    pub(in crate::http) fn sound(&self) -> bool {
        (16..=200).contains(&self.0.len())
            && self
                .0
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':'))
    }

    fn digest(&self) -> Vec<u8> {
        Sha256::digest(self.0.as_bytes()).to_vec()
    }

    fn header(&self, before: &str) -> Option<header::HeaderValue> {
        let text = Zeroizing::new(format!("{before}{}", *self.0));
        let mut value = header::HeaderValue::from_str(&text).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

impl Maker {
    pub(in crate::http) const ALL: [Self; 2] = [Self::Deepl, Self::Google];

    pub(in crate::http) fn name(self) -> &'static str {
        match self {
            Self::Deepl => "deepl",
            Self::Google => "google",
        }
    }

    pub(in crate::http) fn label(self) -> &'static str {
        match self {
            Self::Deepl => "DeepL",
            Self::Google => "Google Translate",
        }
    }

    pub(in crate::http) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|maker| maker.name() == name)
    }

    fn key_setting(self) -> &'static str {
        match self {
            Self::Deepl => "deepl_key",
            Self::Google => "google_translate_key",
        }
    }

    fn scope(self) -> &'static [u8] {
        match self {
            Self::Deepl => b"translator:deepl",
            Self::Google => b"translator:google",
        }
    }

    /// The most texts and characters of one request.
    fn batch(self) -> (usize, usize) {
        match self {
            Self::Deepl => (50, 10_000),
            Self::Google => (100, 5_000),
        }
    }

    /// The key goes to this address only. A test build can name its own.
    fn address(self, key: &Secret) -> String {
        if cfg!(debug_assertions)
            && let Ok(address) = std::env::var("HEYA_TEST_TRANSLATORS_URL")
            && address.starts_with("http://127.0.0.1:")
        {
            return format!("{address}/{}", self.name());
        }
        match self {
            Self::Deepl if key.0.ends_with(":fx") => "https://api-free.deepl.com/v2/translate",
            Self::Deepl => "https://api.deepl.com/v2/translate",
            Self::Google => "https://translation.googleapis.com/language/translate/v2",
        }
        .into()
    }

    /// Its code for a language to translate into.
    fn target(self, language: &str) -> String {
        match (self, language) {
            (Self::Deepl, "en") => "EN-US".into(),
            (Self::Deepl, "pt") => "PT-PT".into(),
            (Self::Deepl, "no") => "NB".into(),
            (Self::Deepl, _) => language.to_uppercase(),
            (Self::Google, _) => language.into(),
        }
    }
}

/// What an administrator chose.
pub(in crate::http) struct Settings {
    pub(in crate::http) order: Vec<Maker>,
    pub(in crate::http) month: i64,
    pub(in crate::http) day: i64,
    keys: HashMap<Maker, Secret>,
}

impl Settings {
    pub(in crate::http) async fn read(pool: &PgPool) -> sqlx::Result<Self> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
                .bind([
                    ORDER_SETTING,
                    MONTH_SETTING,
                    DAY_SETTING,
                    Maker::Deepl.key_setting(),
                    Maker::Google.key_setting(),
                ])
                .fetch_all(pool)
                .await?;
        let value = |name: &str| {
            rows.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let number = |name, default| {
            value(name)
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        let keys = Maker::ALL
            .into_iter()
            .filter_map(|maker| {
                let sealed = value(maker.key_setting())?;
                let key = smb::open(maker.scope(), sealed, "translator key")
                    .ok()
                    .and_then(|plain| String::from_utf8(plain.to_vec()).ok());
                if key.is_none() && unread(maker) {
                    tracing::warn!(translator = maker.name(), "its key cannot be read");
                }
                Some((maker, Secret(Zeroizing::new(key?))))
            })
            .collect();
        Ok(Self {
            order: match value(ORDER_SETTING) {
                None => Maker::ALL.to_vec(),
                Some(value) => value.split(',').filter_map(Maker::named).collect(),
            },
            month: number(MONTH_SETTING, MONTH),
            day: number(DAY_SETTING, DAY),
            keys,
        })
    }

    pub(in crate::http) fn has_key(&self, maker: Maker) -> bool {
        self.keys.contains_key(&maker)
    }

    /// Those that can be asked, the preferred one first.
    pub(super) fn ready(&self) -> Vec<Maker> {
        self.order
            .iter()
            .copied()
            .filter(|maker| self.has_key(*maker))
            .collect()
    }
}

/// Whether this is the first time that the key could not be read.
fn unread(maker: Maker) -> bool {
    static SAID: LazyLock<Mutex<HashSet<Maker>>> = LazyLock::new(Default::default);
    SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(maker)
}

/// Store or forget a key. The caller commits and audits.
pub(in crate::http) async fn set_key(
    conn: &mut PgConnection,
    maker: Maker,
    key: Option<&Secret>,
) -> anyhow::Result<()> {
    match key {
        Some(key) => {
            let sealed = smb::seal(maker.scope(), key.0.as_bytes(), "translator key")?;
            sqlx::query(
                "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
                 ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
            )
            .bind(maker.key_setting())
            .bind(sealed)
            .execute(conn)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=$1")
                .bind(maker.key_setting())
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

/// Why a translator is not asked now.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rest {
    /// It does not take the key. Only another key ends this.
    Refused,
    /// Its own limit for the month is reached.
    Spent,
    /// It did not answer, or asked to wait.
    Later,
}

/// Why, for which key, and until when.
type Resting = (Rest, Vec<u8>, Option<Instant>);
static RESTS: LazyLock<Mutex<HashMap<Maker, Resting>>> = LazyLock::new(Default::default);

/// Only for the key that was refused: an answer to an old key can come after
/// the new one was stored.
fn resting(maker: Maker, key: &Secret) -> Option<Rest> {
    let mut rests = RESTS.lock().unwrap_or_else(|e| e.into_inner());
    let (rest, for_key, until) = rests.get(&maker)?;
    if until.is_some_and(|until| until <= Instant::now()) {
        rests.remove(&maker);
        return None;
    }
    (*for_key == key.digest()).then_some(*rest)
}

fn rest(maker: Maker, key: &Secret, why: Rest, wait: Option<Duration>) {
    tracing::warn!(translator = maker.name(), why = ?why, "translator rests");
    let until = wait.map(|wait| Instant::now() + wait);
    RESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(maker, (why, key.digest(), until));
}

/// Texts that a translator could not do, so that opening the song again does
/// not send them again.
#[derive(Default)]
struct Failed(HashMap<(Maker, Vec<u8>, String), Instant>);
static FAILED: LazyLock<Mutex<Failed>> = LazyLock::new(Default::default);

impl Failed {
    const KEPT: usize = 1_000;
    const FOR: Duration = Duration::from_secs(3_600);

    fn has(&self, maker: Maker, digest: &[u8], language: &str, now: Instant) -> bool {
        self.0
            .get(&(maker, digest.to_vec(), language.to_owned()))
            .is_some_and(|until| *until > now)
    }

    fn add(&mut self, maker: Maker, digest: &[u8], language: &str, now: Instant) {
        if self.0.len() >= Self::KEPT {
            self.0.retain(|_, until| *until > now);
        }
        if self.0.len() >= Self::KEPT
            && let Some(first) = self.0.iter().min_by_key(|(_, until)| **until)
        {
            let first = first.0.clone();
            self.0.remove(&first);
        }
        let key = (maker, digest.to_vec(), language.to_owned());
        self.0.insert(key, now + Self::FOR);
    }
}

/// A stored key gets a new chance, also when it is the same one.
pub(in crate::http) fn wake(maker: Maker) {
    RESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&maker);
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    failed.0.retain(|(known, ..), _| *known != maker);
}

/// `ready`, or what an administrator should know.
pub(in crate::http) fn state(settings: &Settings, maker: Maker) -> &'static str {
    let Some(key) = settings.keys.get(&maker) else {
        return "no_key";
    };
    match resting(maker, key) {
        Some(Rest::Refused) => "key_refused",
        Some(Rest::Spent) => "limit_reached",
        Some(Rest::Later) => "waiting",
        None => "ready",
    }
}

/// What was sent to it in this month.
pub(in crate::http) async fn used(pool: &PgPool, maker: Maker) -> sqlx::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT characters FROM translation_use
         WHERE maker=$1 AND month=date_trunc('month',now() AT TIME ZONE 'utc')::date",
    )
    .bind(maker.name())
    .fetch_optional(pool)
    .await?
    .unwrap_or_default())
}

/// Characters that were counted before a request.
struct Counted {
    account: Uuid,
    maker: Maker,
    month: chrono::NaiveDate,
    day: chrono::NaiveDate,
}

/// Count them for the server and for the account, or for neither. Two requests
/// at once cannot pass a limit together.
async fn count(
    pool: &PgPool,
    settings: &Settings,
    account: Uuid,
    maker: Maker,
    characters: i64,
) -> sqlx::Result<Option<Counted>> {
    let mut tx = pool.begin().await?;
    let month = sqlx::query_scalar(
        "INSERT INTO translation_use AS u(maker,month,characters)
         SELECT $1,date_trunc('month',now() AT TIME ZONE 'utc')::date,$2 WHERE $2<=$3
         ON CONFLICT(maker,month) DO UPDATE SET characters=u.characters+$2
         WHERE u.characters+$2<=$3 RETURNING month",
    )
    .bind(maker.name())
    .bind(characters)
    .bind(settings.month)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(month) = month else {
        return Ok(None);
    };
    let day = sqlx::query_scalar(
        "INSERT INTO translation_shares AS s(account_id,day,characters)
         SELECT $1,(now() AT TIME ZONE 'utc')::date,$2 WHERE $2<=$3
         ON CONFLICT(account_id,day) DO UPDATE SET characters=s.characters+$2
         WHERE s.characters+$2<=$3 RETURNING day",
    )
    .bind(account)
    .bind(characters)
    .bind(settings.day)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(day) = day else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM translation_shares WHERE account_id=$1 AND day<$2")
        .bind(account)
        .bind(day)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(Counted {
        account,
        maker,
        month,
        day,
    }))
}

async fn give_back(pool: &PgPool, counted: &Counted, characters: i64) -> sqlx::Result<()> {
    if characters == 0 {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE translation_use SET characters=greatest(0,characters-$3) WHERE maker=$1 AND month=$2",
    )
    .bind(counted.maker.name())
    .bind(counted.month)
    .bind(characters)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE translation_shares SET characters=greatest(0,characters-$3) WHERE account_id=$1 AND day=$2",
    )
    .bind(counted.account)
    .bind(counted.day)
    .bind(characters)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Lines in another language, one for each that was asked.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub(super) struct Translated {
    maker: String,
    pub(super) lines: Vec<String>,
    source_language: Option<String>,
}

impl Translated {
    pub(super) fn maker(&self) -> Option<Maker> {
        Maker::named(&self.maker)
    }

    /// Whether the song was in this language already.
    pub(super) fn needless(&self, language: &str) -> bool {
        self.source_language
            .as_deref()
            .is_some_and(|source| same_language(source, language))
    }
}

#[derive(Debug)]
pub(super) enum Outcome {
    Here(Translated),
    /// It is being made.
    Pending,
    /// The share of the account or of the month is used up.
    Limit,
    Unavailable,
}

/// `en`, `pt-BR` or `zh-Hant`.
pub(super) fn language_code(text: &str) -> bool {
    let (language, rest) = text
        .split_once('-')
        .map_or((text, None), |(language, rest)| (language, Some(rest)));
    matches!(language.len(), 2 | 3)
        && language.bytes().all(|c| c.is_ascii_lowercase())
        && rest.is_none_or(|rest| {
            let mut bytes = rest.bytes();
            let first = bytes.next().is_some_and(|c| c.is_ascii_uppercase());
            first
                && match rest.len() {
                    2 => bytes.all(|c| c.is_ascii_uppercase()),
                    4 => bytes.all(|c| c.is_ascii_lowercase()),
                    _ => false,
                }
        })
}

/// Whether two codes name one language, without regard to country and script.
pub(super) fn same_language(a: &str, b: &str) -> bool {
    let base = |text: &str| {
        text.split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_lowercase()
    };
    base(a) == base(b)
}

/// The language of a song when it is clear enough. A request for a song that
/// is in the wanted language already would only use up characters.
pub(super) fn spoken(lines: &[String]) -> Option<&'static str> {
    let kana = lines.iter().filter(|line| super::romaji::is_japanese(line));
    let filled = lines
        .iter()
        .filter(|line| line.chars().any(char::is_alphabetic));
    if kana.count() * 2 > filled.count() {
        return Some("ja");
    }
    let found = whatlang::detect(&lines.join("\n")).filter(|found| found.is_reliable())?;
    use whatlang::Lang;
    Some(match found.lang() {
        Lang::Eng => "en",
        Lang::Spa => "es",
        Lang::Por => "pt",
        Lang::Ita => "it",
        Lang::Fra => "fr",
        Lang::Deu => "de",
        Lang::Nld => "nl",
        Lang::Dan => "da",
        Lang::Swe => "sv",
        Lang::Nob => "no",
        Lang::Fin => "fi",
        Lang::Pol => "pl",
        Lang::Ces => "cs",
        Lang::Hun => "hu",
        Lang::Ron => "ro",
        Lang::Tur => "tr",
        Lang::Rus => "ru",
        Lang::Ukr => "uk",
        Lang::Ell => "el",
        Lang::Cmn => "zh",
        Lang::Kor => "ko",
        Lang::Jpn => "ja",
        // The translator finds out itself.
        _ => return None,
    })
}

fn digest(lines: &[String]) -> Vec<u8> {
    let mut hash = Sha256::new();
    for line in lines {
        hash.update(line.as_bytes());
        hash.update(b"\n");
    }
    hash.finalize().to_vec()
}

type Asking = (Vec<u8>, String);
static ASKING: LazyLock<Mutex<HashSet<Asking>>> = LazyLock::new(Default::default);

/// Ends the mark also when the work panics.
struct Asked(Asking);

impl Drop for Asked {
    fn drop(&mut self) {
        ASKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// The lines in this language: kept ones, else newly made ones.
pub(super) async fn read(
    pool: &PgPool,
    settings: Settings,
    account: Uuid,
    lines: Vec<String>,
    from: Option<&'static str>,
    language: String,
) -> sqlx::Result<Outcome> {
    let digest = digest(&lines);
    if let Some(found) = kept(pool, &settings, &digest, &language, lines.len()).await? {
        return Ok(Outcome::Here(found));
    }
    let key = (digest, language);
    if !ASKING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.clone())
    {
        return Ok(Outcome::Pending);
    }
    let (asked, pool) = (Asked(key), pool.clone());
    let task = tokio::spawn(async move {
        let (digest, language) = &asked.0;
        make(&pool, &settings, account, digest, &lines, from, language).await
    });
    match tokio::time::timeout(PATIENCE, task).await {
        Err(_) => Ok(Outcome::Pending),
        Ok(Err(_)) => Ok(Outcome::Unavailable),
        Ok(Ok(made)) => made,
    }
}

/// One that was made before, from the preferred translator if there are more.
async fn kept(
    pool: &PgPool,
    settings: &Settings,
    digest: &[u8],
    language: &str,
    lines: usize,
) -> sqlx::Result<Option<Translated>> {
    let kept: Vec<Translated> = sqlx::query_as(
        "SELECT maker,lines,source_language FROM lyrics_translations
         WHERE text_digest=$1 AND language=$2 AND cardinality(lines)=$3",
    )
    .bind(digest)
    .bind(language)
    .bind(lines as i32)
    .fetch_all(pool)
    .await?;
    Ok(kept.into_iter().min_by_key(|row| {
        let maker = row.maker();
        let place = settings.order.iter().position(|m| Some(*m) == maker);
        place.unwrap_or(usize::MAX)
    }))
}

async fn make(
    pool: &PgPool,
    settings: &Settings,
    account: Uuid,
    digest: &[u8],
    lines: &[String],
    from: Option<&str>,
    language: &str,
) -> sqlx::Result<Outcome> {
    // Another request may have finished just before this one began.
    if let Some(found) = kept(pool, settings, digest, language, lines.len()).await? {
        return Ok(Outcome::Here(found));
    }
    // Blank lines are not sent, and repeated ones once.
    let mut seen = HashSet::new();
    let texts: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| line.chars().any(char::is_alphabetic) && seen.insert(*line))
        .collect();
    let characters: usize = texts.iter().map(|text| text.chars().count()).sum();
    if texts.is_empty() || lines.len() > MAX_LINES || characters > MAX_CHARACTERS {
        return Ok(Outcome::Unavailable);
    }
    let mut limit = false;
    for maker in settings.ready() {
        let Some(key) = settings.keys.get(&maker) else {
            continue;
        };
        if let Some(rest) = resting(maker, key) {
            limit |= rest == Rest::Spent;
            continue;
        }
        let failed = |now| {
            let failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
            failed.has(maker, digest, language, now)
        };
        if failed(Instant::now()) {
            continue;
        }
        let Some(counted) = count(pool, settings, account, maker, characters as i64).await? else {
            limit = true;
            continue;
        };
        let (made, unused) = ask_all(maker, key, &texts, from, language).await;
        give_back(pool, &counted, unused as i64).await?;
        let Some((made, source)) = made else {
            // It would cost the same again, or be refused again.
            if unused < characters || resting(maker, key).is_none() {
                let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
                failed.add(maker, digest, language, Instant::now());
            }
            continue;
        };
        let by_text: HashMap<&str, String> = texts.iter().copied().zip(made).collect();
        let found = Translated {
            maker: maker.name().into(),
            lines: lines
                .iter()
                .map(|line| by_text.get(line.trim()).cloned().unwrap_or_default())
                .collect(),
            source_language: source.or(from.map(str::to_owned)),
        };
        sqlx::query(
            "INSERT INTO lyrics_translations(text_digest,language,maker,lines,source_language)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(digest)
        .bind(language)
        .bind(&found.maker)
        .bind(&found.lines)
        .bind(&found.source_language)
        .execute(pool)
        .await?;
        return Ok(Outcome::Here(found));
    }
    Ok(if limit {
        Outcome::Limit
    } else {
        Outcome::Unavailable
    })
}

/// Texts in groups that one request can hold.
fn groups<'a>(maker: Maker, texts: &[&'a str]) -> Vec<Vec<&'a str>> {
    let (most, characters) = maker.batch();
    let mut groups: Vec<Vec<&str>> = Vec::new();
    let mut size = 0;
    for text in texts {
        let length = text.chars().count();
        match groups.last_mut() {
            Some(group) if group.len() < most && size + length <= characters => {
                group.push(text);
                size += length;
            }
            _ => {
                groups.push(vec![text]);
                size = length;
            }
        }
    }
    groups
}

type Made = (Vec<String>, Option<String>);

/// All texts, or none, and how many characters were surely not counted.
async fn ask_all(
    maker: Maker,
    key: &Secret,
    texts: &[&str],
    from: Option<&str>,
    language: &str,
) -> (Option<Made>, usize) {
    let size = |group: &[&str]| -> usize { group.iter().map(|text| text.chars().count()).sum() };
    let song = texts.join("\n");
    let groups = groups(maker, texts);
    let (mut made, mut source) = (Vec::with_capacity(texts.len()), None);
    for (number, group) in groups.iter().enumerate() {
        match ask(maker, key, group, &song, from, language).await {
            Ok((lines, language)) => {
                made.extend(lines);
                source = source.or(language);
            }
            Err(counted) => {
                let left = groups[number + 1..]
                    .iter()
                    .map(|group| size(group))
                    .sum::<usize>();
                return (None, left + if counted { 0 } else { size(group) });
            }
        }
    }
    (Some((made, source)), 0)
}

/// One request. The error says whether the service may have counted it.
async fn ask(
    maker: Maker,
    key: &Secret,
    texts: &[&str],
    song: &str,
    from: Option<&str>,
    language: &str,
) -> Result<Made, bool> {
    let client = CLIENT.as_ref().ok_or(false)?;
    let mut request = client.post(maker.address(key));
    let target = maker.target(language);
    let mut body = match maker {
        Maker::Deepl => {
            let key = key.header("DeepL-Auth-Key ").ok_or(false)?;
            request = request.header(header::AUTHORIZATION, key);
            // The song around a line is not translated and not counted.
            json!({"text": texts, "target_lang": target, "context": song,
                "split_sentences": "0", "preserve_formatting": true})
        }
        Maker::Google => {
            request = request.header("x-goog-api-key", key.header("").ok_or(false)?);
            json!({"q": texts, "target": target, "format": "text"})
        }
    };
    // Between related languages a guess can be wrong, so only letters count.
    if let Some(from) = from.filter(|from| matches!(*from, "ja" | "ko")) {
        match maker {
            Maker::Deepl => body["source_lang"] = from.to_uppercase().into(),
            Maker::Google => body["source"] = from.into(),
        }
    }
    let body = serde_json::to_vec(&body).map_err(|_| false)?;
    let sent = request
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            rest(maker, key, Rest::Later, Some(Duration::from_secs(30)));
            // Without a connection it got nothing.
            return Err(!error.is_connect());
        }
    };
    let status = response.status();
    let wait = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(1, 3_600);
    let answer = answer(response).await;
    if status.is_success() {
        let made = answer.as_ref().and_then(|answer| lines(maker, answer));
        return match made.filter(|(lines, _)| lines.len() == texts.len()) {
            Some(made) => Ok(made),
            None => {
                rest(maker, key, Rest::Later, Some(Duration::from_secs(30)));
                Err(true)
            }
        };
    }
    let (why, wait) = refusal(maker, status, answer.as_ref(), wait);
    if let Some(why) = why {
        rest(maker, key, why, wait);
    }
    // A server that broke down may have counted it first.
    Err(status.is_server_error())
}

/// What a refusal means for the next requests.
fn refusal(
    maker: Maker,
    status: StatusCode,
    answer: Option<&Value>,
    wait: u64,
) -> (Option<Rest>, Option<Duration>) {
    let says = |what: &str| answer.is_some_and(|answer| answer.to_string().contains(what));
    let hour = Some(Duration::from_secs(3_600));
    match (maker, status.as_u16()) {
        // The month can begin anew at any time, so it is tried again.
        (Maker::Deepl, 456) => (Some(Rest::Spent), hour),
        (Maker::Google, 403) if says("Limit Exceeded") || says("LimitExceeded") => {
            (Some(Rest::Spent), hour)
        }
        (_, 401 | 403) => (Some(Rest::Refused), None),
        (Maker::Google, 400) if says("API_KEY_INVALID") || says("API key not valid") => {
            (Some(Rest::Refused), None)
        }
        (_, 429 | 500..=599) => (Some(Rest::Later), Some(Duration::from_secs(wait))),
        // This text or language does not suit it. Others may.
        _ => (None, None),
    }
}

async fn answer(mut response: reqwest::Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

fn lines(maker: Maker, answer: &Value) -> Option<Made> {
    let (rows, text, source) = match maker {
        Maker::Deepl => (&answer["translations"], "text", "detected_source_language"),
        Maker::Google => (
            &answer["data"]["translations"],
            "translatedText",
            "detectedSourceLanguage",
        ),
    };
    let rows = rows.as_array()?;
    let lines = rows
        .iter()
        .map(|row| {
            let line = row[text].as_str()?.replace(['\n', '\r', '\0'], " ");
            (line.len() <= 8_192).then(|| line.trim().to_owned())
        })
        .collect::<Option<Vec<_>>>()?;
    // The language of most lines. A song can have a line of another one.
    let mut votes: HashMap<String, usize> = HashMap::new();
    for language in rows.iter().filter_map(|row| row[source].as_str()) {
        let language = language
            .split('-')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if language_code(&language) {
            *votes.entry(language).or_default() += 1;
        }
    }
    let source = votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(language, _)| language);
    Some((lines, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_of_languages() {
        for code in ["en", "da", "fil", "pt-BR", "zh-Hant"] {
            assert!(language_code(code), "{code}");
        }
        for code in [
            "", "e", "EN", "en-", "en-us", "en-USA", "english", "en-US-x", "e\u{e9}", "zh-hant",
        ] {
            assert!(!language_code(code), "{code}");
        }
        assert!(same_language("pt-BR", "pt") && !same_language("en", "da"));
    }

    #[test]
    fn the_language_of_a_song() {
        let said =
            |lines: &[&str]| spoken(&lines.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>());
        assert_eq!(
            said(&["この部屋から", "動けなくなって", "One up"]),
            Some("ja")
        );
        assert_eq!(
            said(&[
                "I would like to tell you",
                "that the night is almost over",
                "and we are still here together"
            ]),
            Some("en")
        );
        assert_eq!(said(&["La la la", ""]), None);
        assert_eq!(said(&[]), None);
    }

    #[test]
    fn a_key_travels_only_to_its_service() {
        let key = |text: &str| Secret(Zeroizing::new(text.into()));
        assert!(key("0123456789abcdef-01:fx").sound());
        for bad in [
            "short",
            "0123456789abcdef\n",
            "0123456789abc def",
            "0123456789abcdef/..",
        ] {
            assert!(!key(bad).sound(), "{bad}");
        }
        assert_eq!(
            Maker::Deepl.address(&key("0123456789abcdef:fx")),
            "https://api-free.deepl.com/v2/translate"
        );
        assert_eq!(
            Maker::Deepl.address(&key("0123456789abcdef")),
            "https://api.deepl.com/v2/translate"
        );
        let header = key("0123456789abcdef").header("").unwrap();
        assert!(header.is_sensitive() && !format!("{header:?}").contains("0123"));
    }

    #[test]
    fn a_new_key_does_not_rest_for_the_old_one() {
        let key = |text: &str| Secret(Zeroizing::new(text.into()));
        let (old, new) = (key("0123456789abcdef-old"), key("0123456789abcdef-new"));
        wake(Maker::Google);
        // The answer to the old key arrives after the new one was stored.
        rest(Maker::Google, &old, Rest::Refused, None);
        assert_eq!(resting(Maker::Google, &old), Some(Rest::Refused));
        assert_eq!(resting(Maker::Google, &new), None);
        rest(Maker::Google, &new, Rest::Later, Some(Duration::ZERO));
        assert_eq!(resting(Maker::Google, &new), None);
    }

    #[test]
    fn failed_texts_are_remembered_for_a_while() {
        let (mut failed, now) = (Failed::default(), Instant::now());
        failed.add(Maker::Deepl, &[1], "en", now);
        assert!(failed.has(Maker::Deepl, &[1], "en", now));
        assert!(!failed.has(Maker::Google, &[1], "en", now));
        assert!(!failed.has(Maker::Deepl, &[1], "da", now));
        assert!(!failed.has(Maker::Deepl, &[1], "en", now + Failed::FOR));
        for number in 0..Failed::KEPT + 5 {
            let later = now + Duration::from_secs(1);
            failed.add(Maker::Deepl, &number.to_le_bytes(), "en", later);
        }
        assert_eq!(failed.0.len(), Failed::KEPT);
        assert!(!failed.has(Maker::Deepl, &[1], "en", now));
    }

    #[test]
    fn answers_become_lines() {
        let deepl = json!({"translations": [
            {"detected_source_language": "JA", "text": "I can't move\nfrom here"},
            {"detected_source_language": "EN", "text": "One up"},
            {"detected_source_language": "JA", "text": " Escape "}]});
        assert_eq!(
            lines(Maker::Deepl, &deepl).unwrap(),
            (
                vec![
                    "I can't move from here".into(),
                    "One up".into(),
                    "Escape".into()
                ],
                Some("ja".into())
            )
        );
        let google = json!({"data": {"translations": [
            {"translatedText": "Hello", "detectedSourceLanguage": "zh-CN"}]}});
        assert_eq!(
            lines(Maker::Google, &google).unwrap(),
            (vec!["Hello".into()], Some("zh".into()))
        );
        for bad in [json!({}), json!({"translations": [{"text": 1}]}), json!([])] {
            assert!(lines(Maker::Deepl, &bad).is_none());
        }
    }

    #[test]
    fn requests_stay_within_their_size() {
        let line = "a".repeat(3_000);
        let texts = [line.as_str(), &line, "b"];
        let sizes = |maker| -> Vec<usize> { groups(maker, &texts).iter().map(Vec::len).collect() };
        assert_eq!(sizes(Maker::Google), [1, 2]);
        assert_eq!(sizes(Maker::Deepl), [3]);
        let many = vec!["x"; 120];
        assert_eq!(groups(Maker::Deepl, &many).len(), 3);
        assert!(groups(Maker::Deepl, &[]).is_empty());
    }

    #[test]
    fn refusals_say_what_comes_next() {
        let said = |maker, status, answer: Value| {
            refusal(
                maker,
                StatusCode::from_u16(status).unwrap(),
                Some(&answer),
                60,
            )
            .0
        };
        assert_eq!(said(Maker::Deepl, 456, json!({})), Some(Rest::Spent));
        assert_eq!(said(Maker::Deepl, 403, json!({})), Some(Rest::Refused));
        assert_eq!(said(Maker::Deepl, 429, json!({})), Some(Rest::Later));
        assert_eq!(said(Maker::Deepl, 400, json!({})), None);
        let limit = json!({"error": {"message": "User Rate Limit Exceeded"}});
        assert_eq!(said(Maker::Google, 403, limit), Some(Rest::Spent));
        assert_eq!(said(Maker::Google, 403, json!({})), Some(Rest::Refused));
        let key = json!({"error": {"message": "API key not valid. Please pass a valid API key."}});
        assert_eq!(said(Maker::Google, 400, key), Some(Rest::Refused));
    }
}
