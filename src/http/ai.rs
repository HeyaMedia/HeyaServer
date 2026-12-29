//! What Heya asks an AI provider, with which key, and for how much money. An
//! administrator turns it on. Nothing is sent before that.
mod account;
mod assistant;
mod facts;
mod host;
mod live;
mod models;
mod pictures;
mod provider;
mod recap;
mod script;
mod sound;
mod titles;
mod tonight;
mod voices;
mod watch;
mod weather;

use std::{
    net::IpAddr,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use chrono::NaiveDate;
use reqwest::Url;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

use crate::{
    http::ApiError,
    smb::{self, Password},
};

pub(super) use assistant::{Event, events};
pub(super) use models::{Fit, Offered, attempt};
use provider::ask_whole;
pub(in crate::http) use provider::{Question, Shaped, ask, ask_shaped};
pub(super) use script::CHARACTERS;

pub(super) use voices::{Voice, ask as voices, sound as is_voice, suggested};

pub(super) fn routes() -> aide::axum::ApiRouter<PgPool> {
    account::routes()
        .merge(assistant::routes())
        .merge(host::routes())
        .merge(pictures::routes())
        .merge(recap::routes())
        .merge(titles::routes())
        .merge(tonight::routes())
}

pub(super) const ON_SETTING: &str = "ai_enabled";
pub(super) const ADDRESS_SETTING: &str = "ai_address";
pub(super) const MONTH_SETTING: &str = "ai_cents_per_month";
const KEY_SETTING: &str = "ai_key";
pub(super) const OPENAI: &str = "https://api.openai.com/v1";
/// Five dollars.
const MONTH: i64 = 500;
/// The most that an administrator can allow: 10,000 dollars.
pub(super) const MOST_CENTS: i64 = 1_000_000;
const MICROS_PER_CENT: i64 = 10_000;
const VOICE_SETTING: &str = "ai_voice_";

/// Holds the voice of the radio host for a character.
pub(super) fn voice_setting(character: &str) -> String {
    format!("{VOICE_SETTING}{character}")
}

/// Something that Heya uses a model for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::http) enum Task {
    Assistant,
    /// Films and shows from a description.
    Titles,
    /// What to watch now.
    Tonight,
    /// What happened in a show so far.
    Recap,
    /// A cover for a playlist.
    Covers,
    /// The voice of the host of the radio.
    Host,
    /// What that host says between two songs.
    HostWords,
    /// Suggestions for the matches that wait for a person.
    Tidy,
}

/// What a model makes. One kind cannot take the place of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Makes {
    Text,
    Pictures,
    Speech,
}

impl Makes {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Pictures => "pictures",
            Self::Speech => "speech",
        }
    }
}

impl Task {
    pub(super) const ALL: [Self; 8] = [
        Self::Assistant,
        Self::Titles,
        Self::Tonight,
        Self::Recap,
        Self::Covers,
        Self::Host,
        Self::HostWords,
        Self::Tidy,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Assistant => "assistant",
            Self::Titles => "titles",
            Self::Tonight => "tonight",
            Self::Recap => "recap",
            Self::Covers => "covers",
            Self::Host => "host",
            Self::HostWords => "host_words",
            Self::Tidy => "tidy",
        }
    }

    /// For a client that does not know the task.
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Assistant => "Assistant",
            Self::Titles => "Find a film or show from a description",
            Self::Tonight => "What to watch tonight",
            Self::Recap => "What happened in a show so far",
            Self::Covers => "Covers for playlists",
            Self::Host => "Radio host",
            Self::HostWords => "Words of the radio host",
            Self::Tidy => "Suggest matches for titles that wait",
        }
    }

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|task| task.name() == name)
    }

    pub(super) fn setting(self) -> &'static str {
        match self {
            Self::Assistant => "ai_model_assistant",
            Self::Titles => "ai_model_titles",
            Self::Tonight => "ai_model_tonight",
            Self::Recap => "ai_model_recap",
            Self::Covers => "ai_model_covers",
            Self::Host => "ai_model_host",
            Self::HostWords => "ai_model_host_words",
            Self::Tidy => "ai_model_tidy",
        }
    }

    /// Holds true while an administrator has turned the task off.
    pub(super) fn off_setting(self) -> &'static str {
        match self {
            Self::Assistant => "ai_off_assistant",
            Self::Titles => "ai_off_titles",
            Self::Tonight => "ai_off_tonight",
            Self::Recap => "ai_off_recap",
            Self::Covers => "ai_off_covers",
            Self::Host => "ai_off_host",
            Self::HostWords => "ai_off_host_words",
            Self::Tidy => "ai_off_tidy",
        }
    }

    pub(super) fn needs(self) -> Makes {
        match self {
            Self::Covers => Makes::Pictures,
            Self::Host => Makes::Speech,
            _ => Makes::Text,
        }
    }

    /// Whether the model can do this. Nobody knows it of one that is not listed.
    pub(super) fn takes(self, model: &Model) -> bool {
        models::listed(&model.id).is_none_or(|known| known.makes == self.needs())
    }

    fn default_model(self) -> Model {
        match self {
            Self::Assistant
            | Self::Titles
            | Self::Tonight
            | Self::Recap
            | Self::HostWords
            | Self::Tidy => MODELS[1].model(),
            Self::Covers => MODELS[4].model(),
            Self::Host => MODELS[7].model(),
        }
    }
}

/// Millionths of a dollar for a million tokens, and for a minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Prices {
    pub(super) input: i64,
    pub(super) cached: i64,
    pub(super) output: i64,
    /// For models that are paid by the time they listen and speak.
    pub(super) minute: i64,
}

pub(super) struct Known {
    pub(super) id: &'static str,
    pub(super) makes: Makes,
    pub(super) prices: Prices,
}

impl Known {
    fn model(&self) -> Model {
        Model {
            id: self.id.into(),
            prices: self.prices,
        }
    }
}

const fn known(id: &'static str, input: i64, cached: i64, output: i64) -> Known {
    Known {
        id,
        makes: Makes::Text,
        prices: Prices {
            input,
            cached,
            output,
            minute: 0,
        },
    }
}

/// A picture has one price for what is sent, the text.
const fn paints(id: &'static str) -> Known {
    Known {
        makes: Makes::Pictures,
        ..known(id, 5_000_000, 1_250_000, 30_000_000)
    }
}

/// The price of speech. The few tokens of its text would cost less.
const fn speaks(id: &'static str, input: i64, output: i64) -> Known {
    Known {
        makes: Makes::Speech,
        ..known(id, input, input, output)
    }
}

/// Talks with a person, and is paid by the minute.
const fn talks(id: &'static str, minute: i64) -> Known {
    Known {
        id,
        makes: Makes::Speech,
        prices: Prices {
            input: 0,
            cached: 0,
            output: 0,
            minute,
        },
    }
}

/// The models of OpenAI for this, with the standard prices of 27 December 2026:
/// <https://developers.openai.com/api/docs/pricing>.
pub(super) const MODELS: [Known; 9] = [
    known("gpt-6.3-astra", 8_000_000, 400_000, 40_000_000),
    known("gpt-6.2-sol", 2_000_000, 100_000, 10_000_000),
    known("gpt-6.1-terra", 1_000_000, 50_000, 5_000_000),
    known("gpt-6-luna", 100_000, 10_000, 500_000),
    paints("gpt-image-2.5-flare"),
    paints("gpt-image-2.6-flare"),
    paints("gpt-image-2.6-sunburst"),
    talks("gpt-live-1.2", 50_000),
    speaks("gpt-audio-1.5", 2_500_000, 64_000_000),
];

/// Whether this can be the name of a model.
fn named(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':' | b'/'))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Model {
    pub(super) id: String,
    pub(super) prices: Prices,
}

impl Model {
    /// A listed model, or one of another provider with its prices.
    pub(super) fn new(id: &str, prices: Option<Prices>) -> Option<Self> {
        if let Some(known) = models::listed(id) {
            return Some(known.model());
        }
        let prices = prices.filter(|_| named(id))?;
        // 1,000 dollars for a million tokens is more than any model costs.
        [prices.input, prices.cached, prices.output, prices.minute]
            .iter()
            .all(|price| (0..=1_000_000_000).contains(price))
            .then(|| Self {
                id: id.into(),
                prices,
            })
    }

    /// Whether it is talked with, over a connection that stays open.
    pub(super) fn live(&self) -> bool {
        self.id.starts_with("gpt-live")
    }

    /// As it is stored: the name, and the prices of one that is not listed.
    pub(super) fn stored(&self) -> String {
        if models::listed(&self.id).is_some() {
            return self.id.clone();
        }
        let Prices {
            input,
            cached,
            output,
            minute,
        } = self.prices;
        format!("{} {input} {cached} {output} {minute}", self.id)
    }

    fn read(text: &str) -> Option<Self> {
        let mut parts = text.split(' ');
        let id = parts.next()?;
        let numbers: Vec<i64> = parts.map_while(|part| part.parse().ok()).collect();
        let prices = match numbers[..] {
            [input, cached, output, ref minute @ ..] if minute.len() < 2 => Some(Prices {
                input,
                cached,
                output,
                minute: minute.first().copied().unwrap_or_default(),
            }),
            _ => None,
        };
        Self::new(id, prices)
    }

    /// Rounded up, so that many small requests do not pass the limit. Tokens
    /// that the provider keeps for later cost a quarter more.
    fn cost(&self, tokens: Tokens) -> i64 {
        let Prices {
            input,
            cached,
            output,
            minute,
        } = self.prices;
        let part = |tokens: i64, price: i64| i128::from(tokens.max(0)) * i128::from(price);
        let fresh = tokens.input - tokens.cached - tokens.kept;
        let quarters = part(fresh, input) * 4
            + part(tokens.cached, cached) * 4
            + part(tokens.kept, input) * 5
            + part(tokens.output, output) * 4;
        let time = (part(tokens.ms, minute) + 59_999) / 60_000;
        i64::try_from((quarters + 3_999_999) / 4_000_000 + time).unwrap_or(i64::MAX)
    }
}

/// What a request used, as the provider counts it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Tokens {
    /// All of the input, with the next two.
    input: i64,
    /// Read from what the provider kept.
    cached: i64,
    /// Kept there for later.
    kept: i64,
    /// With the thinking.
    output: i64,
    /// How long it listened and spoke.
    ms: i64,
}

/// Why there is no answer. The codes are part of the API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::http) enum Trouble {
    /// An administrator has not allowed it for the account.
    NotAllowed,
    /// The account turned it off for itself.
    OffForAccount,
    Off,
    NoKey,
    LimitReached,
    /// The provider does not take the key.
    KeyRefused,
    /// The provider wants to be paid first.
    NoCredit,
    ModelUnknown,
    /// It asked to wait.
    Waiting,
    Unreachable,
    /// The question is longer than one request can hold.
    TooLong,
    /// It is against the rules of the provider.
    Declined,
    /// It does not have the voice, or the key may not use it.
    VoiceRefused,
    Failed,
}

impl Trouble {
    pub(in crate::http) fn code(self) -> &'static str {
        match self {
            Self::NotAllowed => "not_allowed",
            Self::OffForAccount => "off_for_account",
            Self::Off => "off",
            Self::NoKey => "no_key",
            Self::LimitReached => "limit_reached",
            Self::KeyRefused => "key_refused",
            Self::NoCredit => "no_credit",
            Self::ModelUnknown => "model_unknown",
            Self::Waiting => "waiting",
            Self::Unreachable => "unreachable",
            Self::TooLong => "too_long",
            Self::Declined => "declined",
            Self::VoiceRefused => "voice_refused",
            Self::Failed => "failed",
        }
    }
}

/// The answer of a request that needs the model.
fn refused(trouble: Trouble) -> ApiError {
    let status = match trouble {
        Trouble::NotAllowed | Trouble::OffForAccount => StatusCode::FORBIDDEN,
        _ => StatusCode::CONFLICT,
    };
    ApiError::new(status, trouble.code())
}

/// Where requests go: HTTPS, or a machine of the home network.
pub(super) fn address(text: &str) -> Option<String> {
    let text = text.trim().trim_end_matches('/');
    let url = Url::parse(text).ok().filter(|_| text.len() <= 300)?;
    let host = url.host_str()?;
    let home = host.trim_matches(['[', ']']).parse::<IpAddr>().map_or_else(
        |_| host == "localhost" || host.ends_with(".local") || !host.contains('.'),
        |ip| match ip {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        },
    );
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    let allowed = match url.scheme() {
        "https" => true,
        "http" => home,
        _ => false,
    };
    (plain && allowed).then(|| text.to_owned())
}

pub(super) fn sound(key: &Password) -> bool {
    (8..=500).contains(&key.len()) && key.expose().bytes().all(|c| c.is_ascii_graphic())
}

/// What an administrator chose.
#[derive(Clone)]
pub(in crate::http) struct Settings {
    pub(super) on: bool,
    pub(super) address: String,
    /// In cents.
    pub(super) month: i64,
    models: Vec<(Task, Model)>,
    off: Vec<Task>,
    key: Option<Password>,
    /// The voice that an administrator chose for a character.
    voices: Vec<(&'static str, String)>,
}

/// A key is sealed for its address, so that it cannot go to another one.
fn scope(address: &str) -> Vec<u8> {
    format!("ai:{address}").into_bytes()
}

impl Settings {
    pub(in crate::http) async fn read(pool: &PgPool) -> sqlx::Result<Self> {
        let voices = CHARACTERS.each_ref().map(|one| voice_setting(one.code));
        let names: Vec<&str> = [ON_SETTING, ADDRESS_SETTING, MONTH_SETTING, KEY_SETTING]
            .into_iter()
            .chain(Task::ALL.map(Task::setting))
            .chain(Task::ALL.map(Task::off_setting))
            .chain(voices.iter().map(String::as_str))
            .collect();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
                .bind(names)
                .fetch_all(pool)
                .await?;
        let value = |name: &str| {
            rows.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let address = value(ADDRESS_SETTING).unwrap_or(OPENAI).to_owned();
        let key = value(KEY_SETTING).and_then(|sealed| {
            let plain = smb::open(&scope(&address), sealed, "AI key");
            if let Err(error) = &plain {
                tracing::warn!(%error, "the AI key cannot be read");
            }
            String::from_utf8(plain.ok()?.to_vec())
                .ok()
                .map(Password::new)
        });
        Ok(Self {
            on: value(ON_SETTING) == Some("true"),
            month: value(MONTH_SETTING)
                .and_then(|value| value.parse().ok())
                .unwrap_or(MONTH),
            models: Task::ALL
                .into_iter()
                .map(|task| {
                    let model = value(task.setting()).and_then(Model::read);
                    (task, model.unwrap_or_else(|| task.default_model()))
                })
                .collect(),
            off: Task::ALL
                .into_iter()
                .filter(|task| value(task.off_setting()) == Some("true"))
                .collect(),
            voices: CHARACTERS
                .iter()
                .zip(&voices)
                .filter_map(|(one, name)| Some((one.code, value(name)?.to_owned())))
                .collect(),
            address,
            key,
        })
    }

    /// What an administrator chose for the character.
    pub(super) fn voice(&self, character: &str) -> Option<&str> {
        let found = self.voices.iter().find(|(of, _)| *of == character);
        found.map(|(_, voice)| voice.as_str())
    }

    pub(super) fn model(&self, task: Task) -> Model {
        self.models
            .iter()
            .find(|(known, _)| *known == task)
            .map_or_else(|| task.default_model(), |(_, model)| model.clone())
    }

    /// The same with another model for this task.
    pub(super) fn with(mut self, task: Task, model: Model) -> Self {
        self.models.retain(|(of, _)| *of != task);
        self.models.push((task, model));
        self
    }

    pub(super) fn has_key(&self) -> bool {
        self.key.is_some()
    }

    /// Whether a request can be sent now. A provider at home may need no key.
    fn ready(&self) -> Result<(), Trouble> {
        if !self.on {
            return Err(Trouble::Off);
        }
        if self.key.is_none() && self.address == OPENAI {
            return Err(Trouble::NoKey);
        }
        match resting(&self.digest()) {
            Some(trouble) => Err(trouble),
            None => Ok(()),
        }
    }

    pub(super) fn has(&self, task: Task) -> bool {
        !self.off.contains(&task)
    }

    /// Why a question of this task would not be answered now, or nothing.
    pub(in crate::http) async fn trouble(
        &self,
        pool: &PgPool,
        task: Task,
    ) -> sqlx::Result<Option<Trouble>> {
        if !self.has(task) {
            return Ok(Some(Trouble::Off));
        }
        self.state(pool, task).await
    }

    /// The same, without the switch of the task.
    pub(super) async fn state(&self, pool: &PgPool, task: Task) -> sqlx::Result<Option<Trouble>> {
        if let Err(trouble) = self.ready() {
            return Ok(Some(trouble));
        }
        // Less than a short question needs is as good as nothing.
        let short = self.model(task).cost(Tokens {
            input: 10_000,
            output: 500,
            ms: 30_000,
            ..Tokens::default()
        });
        let left = self.month * MICROS_PER_CENT - used(pool).await?;
        Ok((self.month == 0 || left < short).then_some(Trouble::LimitReached))
    }

    /// The address and the key, for what is only true of these.
    fn digest(&self) -> Vec<u8> {
        let mut hash = Sha256::new();
        hash.update(self.address.as_bytes());
        hash.update([0]);
        hash.update(self.key.as_ref().map_or("", |key| key.expose()));
        hash.finalize().to_vec()
    }
}

/// Store or forget the key. The caller commits and audits.
pub(super) async fn set_key(
    conn: &mut PgConnection,
    address: &str,
    key: Option<&Password>,
) -> anyhow::Result<()> {
    let sealed = key
        .map(|key| smb::seal(&scope(address), key.expose().as_bytes(), "AI key"))
        .transpose()?;
    match sealed {
        Some(sealed) => sqlx::query(
            "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
        )
        .bind(KEY_SETTING)
        .bind(sealed),
        None => sqlx::query("DELETE FROM config WHERE account_id IS NULL AND key=$1")
            .bind(KEY_SETTING),
    }
    .execute(conn)
    .await?;
    Ok(())
}

/// Why the provider is not asked now, for which address and key, and until when.
type Rest = (Trouble, Vec<u8>, Option<Instant>);
static REST: LazyLock<Mutex<Option<Rest>>> = LazyLock::new(Default::default);

fn resting(digest: &[u8]) -> Option<Trouble> {
    let mut rest = REST.lock().unwrap_or_else(PoisonError::into_inner);
    let (trouble, of, until) = rest.as_ref()?;
    if until.is_some_and(|until| until <= Instant::now()) {
        *rest = None;
        return None;
    }
    // An answer to an old key can come after the new one was stored.
    (of == digest).then_some(*trouble)
}

fn rest(settings: &Settings, trouble: Trouble, wait: Option<Duration>) {
    tracing::warn!(why = trouble.code(), "the AI provider rests");
    let until = wait.map(|wait| Instant::now() + wait);
    *REST.lock().unwrap_or_else(PoisonError::into_inner) =
        Some((trouble, settings.digest(), until));
}

/// Another try is wanted, also with the same key.
pub(super) fn wake() {
    *REST.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Millionths of a dollar in this month (UTC).
async fn used(pool: &PgPool) -> sqlx::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT micros FROM ai_months WHERE month=date_trunc('month',now() AT TIME ZONE 'utc')::date",
    )
    .fetch_optional(pool)
    .await?
    .unwrap_or_default())
}

/// Cents in this month, rounded up.
pub(super) async fn used_cents(pool: &PgPool) -> sqlx::Result<i64> {
    let micros = used(pool).await?;
    Ok(micros / MICROS_PER_CENT + i64::from(micros % MICROS_PER_CENT > 0))
}

/// Money that was counted before a request.
struct Counted {
    month: NaiveDate,
    task: Task,
    model: String,
    micros: i64,
}

/// Count the most that a request can cost, or nothing when that would pass the
/// limit of the month.
async fn count(
    pool: &PgPool,
    settings: &Settings,
    task: Task,
    model: &Model,
    most: Tokens,
) -> sqlx::Result<Option<Counted>> {
    let limit = settings.month.saturating_mul(MICROS_PER_CENT);
    let micros = model.cost(most);
    if limit == 0 {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let month: Option<NaiveDate> = sqlx::query_scalar(
        "INSERT INTO ai_months AS m(month,micros)
         SELECT date_trunc('month',now() AT TIME ZONE 'utc')::date,$1 WHERE $1<=$2
         ON CONFLICT(month) DO UPDATE SET micros=m.micros+$1
         WHERE m.micros+$1<=$2 RETURNING month",
    )
    .bind(micros)
    .bind(limit)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(month) = month else {
        return Ok(None);
    };
    sqlx::query(
        "INSERT INTO ai_use AS u(month,task,model,micros,requests) VALUES($1,$2,$3,$4,1)
         ON CONFLICT(month,task,model) DO UPDATE SET micros=u.micros+$4,requests=u.requests+1",
    )
    .bind(month)
    .bind(task.name())
    .bind(&model.id)
    .bind(micros)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(Counted {
        month,
        task,
        model: model.id.clone(),
        micros,
    }))
}

/// Put what the request did cost in place of what was counted before it.
async fn settle(
    pool: &PgPool,
    counted: &Counted,
    model: &Model,
    tokens: Tokens,
) -> sqlx::Result<()> {
    let change = model.cost(tokens) - counted.micros;
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE ai_months SET micros=greatest(0,micros+$2) WHERE month=$1")
        .bind(counted.month)
        .bind(change)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE ai_use SET micros=greatest(0,micros+$4),input_tokens=input_tokens+$5,
             output_tokens=output_tokens+$6 WHERE month=$1 AND task=$2 AND model=$3",
    )
    .bind(counted.month)
    .bind(counted.task.name())
    .bind(&counted.model)
    .bind(change)
    .bind(tokens.input)
    .bind(tokens.output)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Tell every account that may use AI to look again whether it can.
pub(super) async fn tell_accounts(conn: &mut PgConnection) -> sqlx::Result<()> {
    let accounts: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE NOT disabled AND NOT ai_off AND (is_admin OR may_use_ai) ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;
    for account in accounts {
        crate::http::note_change(conn, Some(account), "/v1/account/ai").await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: i64, cached: i64, kept: i64, output: i64) -> Tokens {
        Tokens {
            input,
            cached,
            kept,
            output,
            ms: 0,
        }
    }

    #[test]
    fn a_request_costs_what_the_provider_charges() {
        let sol = Task::Assistant.default_model();
        assert_eq!(sol.id, "gpt-6.2-sol");
        assert_eq!(sol.cost(tokens(1_000_000, 0, 0, 0)), 2_000_000);
        assert_eq!(sol.cost(tokens(1_000_000, 1_000_000, 0, 0)), 100_000);
        assert_eq!(sol.cost(tokens(1_000_000, 0, 1_000_000, 0)), 2_500_000);
        assert_eq!(sol.cost(tokens(175, 0, 0, 36)), 710);
        // Never less than it was.
        assert_eq!(MODELS[3].model().cost(tokens(1, 0, 0, 0)), 1);
        assert_eq!(sol.cost(tokens(0, 0, 0, 0)), 0);
        // Five cents for a minute.
        let live = Task::Host.default_model();
        assert!(live.live());
        let time = |ms| Tokens {
            ms,
            ..tokens(9, 0, 0, 9)
        };
        assert_eq!(live.cost(time(60_000)), 50_000);
        assert_eq!(live.cost(time(20_001)), 16_668);
        assert_eq!(sol.cost(time(20_001)), sol.cost(time(0)));
    }

    #[test]
    fn a_model_without_a_price_is_refused() {
        let prices = Prices {
            input: 0,
            cached: 0,
            output: 150_000,
            minute: 7,
        };
        assert!(Model::new("llama-4", None).is_none());
        assert!(Model::new("a b", Some(prices)).is_none());
        let other = Model::new("llama-4", Some(prices)).unwrap();
        // It was stored before there were prices for a minute.
        assert_eq!(Model::read("a 1 2 3").unwrap().prices.minute, 0);
        assert!(Model::read("a 1 2 3 4 5").is_none());
        assert_eq!(Model::read(&other.stored()), Some(other));
        // The prices of a listed one are not for the caller to say.
        let listed = Model::new("gpt-6-luna", Some(prices)).unwrap();
        assert_eq!(listed.prices, MODELS[3].prices);
        assert_eq!(Model::read(&listed.stored()), Some(listed));
    }

    #[test]
    fn a_key_does_not_travel_in_the_clear() {
        for good in [
            "https://api.openai.com/v1/",
            "http://127.0.0.1:8080/v1",
            "http://192.168.1.5:11434/v1",
            "http://ollama:11434/v1",
        ] {
            assert_eq!(address(good).as_deref(), Some(good.trim_end_matches('/')));
        }
        for bad in [
            "http://api.openai.com/v1",
            "http://8.8.8.8/v1",
            "https://name:word@example.org/v1",
            "https://example.org/v1?key=1",
            "file:///etc/passwd",
            "",
        ] {
            assert_eq!(address(bad), None, "{bad}");
        }
    }
}
