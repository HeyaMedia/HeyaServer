//! The host of the radio: a few spoken sentences between two songs, from what
//! Heya knows about them. The client asks while a song still plays, so that
//! music never waits.
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use aide::axum::{
    ApiRouter,
    routing::{get_with, post_with},
};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{FixedOffset, Local, Utc};
use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Settings, Task, Trouble,
    account::{self, Chosen},
    assistant::leave,
    facts::{self, Song, fact},
    recap::language,
    refused,
    script::{self, ANGLES, CHARACTERS, Character, Spoken, Wish as Script},
    voices::{self, Problem as VoiceProblem, Voice},
    weather::{self, Place, Spot, Town},
};
use crate::{
    account::{digest, token},
    http::{
        ApiError, Problem,
        admin::errors,
        client::{Identity, Session, SignedIn, hidden, protected, signed_in},
        openapi::{TICKET_SECURITY, media_types, response_header},
        tools::{Caller, Change},
    },
    library::volume::range,
};

/// A break is played soon after it was made.
const KEPT: Duration = Duration::from_secs(60 * 60);
const MOST_KEPT: usize = 60;
/// More than any radio needs. A client that asks without end stops here.
const MOST_AN_HOUR: usize = 20;
/// New samples of voices for one account.
const MOST_SAMPLES: usize = 30;
/// After this time without a break the host says again what it is.
const AWAY: Duration = Duration::from_secs(2 * 60 * 60);
const MOST_SONGS: i32 = 50;
/// Breaks that the host remembers, so that it does not repeat itself.
const REMEMBERED: usize = 10;
/// The weather belongs in few breaks: none of the first ones of a session, and
/// one an hour after that.
const NO_WEATHER_IN: usize = 2;
const DRY: Duration = Duration::from_secs(60 * 60);
/// Who wants the same sample waits for the one who pays. Two voices that share
/// one of these only wait for each other.
static MAKING: [tokio::sync::Mutex<()>; 16] = [const { tokio::sync::Mutex::const_new(()) }; 16];

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/account/radio-host",
            get_with(read, |op| {
                protected(op)
                    .id("radioHost")
                    .tag("Account")
                    .summary("Read how the radio host speaks for this account")
                    .response::<200, Json<View>>()
            })
            .put_with(set, |op| {
                let op = signed_in(op)
                    .id("setRadioHost")
                    .tag("Account")
                    .summary("Turn the radio host on or off, and choose how it speaks")
                    .response::<200, Json<View>>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/assistant/places",
            get_with(places, |op| {
                let op = protected(op)
                    .id("searchPlaces")
                    .tag("Assistant")
                    .summary("Find the town whose weather the radio host can mention")
                    .response::<200, Json<Places>>();
                let op = errors::<400>(op, &["invalid_input"]);
                let op = errors::<403>(op, account::REFUSED);
                errors::<409>(op, &["off", "places_unreachable"])
            }),
        )
        .api_route(
            "/v1/assistant/breaks",
            post_with(speak, |op| {
                let op = protected(op)
                    .id("speakBreak")
                    .tag("Assistant")
                    .summary("Let the radio host speak between two songs")
                    .description("It takes about as long as the host speaks, and ten seconds more, so ask in the last 75 seconds of the song before. The same two songs give the same break again for an hour. Ending the request stops it, and saves the rest of its cost.")
                    .response::<200, Json<Break>>();
                let op = errors::<400>(op, &["invalid_input"]);
                let op = errors::<403>(op, account::REFUSED);
                let op = errors::<404>(op, &["not_found"]);
                errors::<409>(op, &["host_off", "host_busy", "host_resting", "off", "no_key",
                    "limit_reached", "key_refused", "no_credit", "model_unknown", "declined", "waiting",
                    "unreachable", "failed"])
            }),
        )
        .api_route(
            "/v1/assistant/voices",
            post_with(sample, |op| {
                let op = signed_in(op)
                    .id("sampleVoice")
                    .tag("Assistant")
                    .summary("Hear how a voice of the radio host sounds")
                    .description("The host speaks between two invented songs. It need not be turned on. The server keeps each sample, so that it is paid for once. A new one takes about as long as the voice speaks, and ten seconds more. Ending the request does not stop it. With `voice_refused`, `value` holds what the provider said.")
                    .response::<200, Json<Break>>();
                let op = errors::<400>(op, &["invalid_input"]);
                let op = errors::<403>(op, account::REFUSED);
                errors::<409>(op, &["host_resting", "voice_refused", "off", "no_key", "limit_reached", "key_refused",
                    "no_credit", "model_unknown", "declined", "waiting", "unreachable", "failed"])
            }),
        )
        .api_route(
            "/v1/assistant/breaks/{id}/sound",
            get_with(sound, |op| {
                op.security_requirement(TICKET_SECURITY)
                    .id("breakSound")
                    .tag("Assistant")
                    .summary("Load the sound of a break by its ticket")
                    .response_with::<200, Bytes, _>(|r| {
                        response_header(media_types(r, &["audio/mpeg"]), "Accept-Ranges", "bytes")
                    })
                    .response_with::<206, Bytes, _>(|r| media_types(r, &["audio/mpeg"]))
                    .response::<404, Json<Problem>>()
                    .response::<416, ()>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RadioHostChange")]
struct Choice {
    on: bool,
    /// It speaks after so many songs, by chance from this to `songs_to`. 1 to 50.
    songs_from: i32,
    songs_to: i32,
    /// One of `voices`, or any other name that the provider knows. Null is the
    /// one that fits the character.
    #[serde(default)]
    voice: Option<String>,
    /// A code such as `da`. Null is the language of the app.
    language: Option<String>,
    /// One of `characters`. Left out, it stays as it is.
    #[serde(default)]
    character: Option<String>,
    /// The ID of a town that was found in the last hour, or the one that is
    /// chosen. Null removes it. Left out, it stays as it is.
    #[serde(default, deserialize_with = "sent")]
    place: Option<Option<String>>,
}

/// A field that was sent, as distinct from one that was left out.
fn sent<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(input).map(Some)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RadioHost")]
struct View {
    on: bool,
    /// The client picks a new number from this to `songs_to` after each break.
    songs_from: i32,
    songs_to: i32,
    /// The one that speaks.
    voice: String,
    /// What the person chose, also when it cannot speak now.
    voice_chosen: Option<String>,
    /// Nobody chose one, so it follows the character.
    voice_fits: bool,
    /// The one that speaks when the person chooses none.
    voice_suggested: String,
    /// Why another voice speaks than the chosen one.
    voice_problem: Option<VoiceProblem>,
    language: Option<String>,
    /// The names in `voice_list`.
    voices: Vec<String>,
    /// Those that Heya knows for the present model.
    voice_list: Vec<Voice>,
    /// How it talks: a code.
    character: &'static str,
    characters: Vec<&'static str>,
    /// The town whose weather it can mention.
    place: Option<Place>,
    #[serde(skip)]
    spot: Option<Spot>,
    #[serde(skip)]
    choice: voices::Choice,
}

impl View {
    async fn of(pool: &PgPool, settings: &Settings, account: Uuid) -> sqlx::Result<Self> {
        let rows: HashMap<String, String> = sqlx::query_as(
            "SELECT key,value FROM config WHERE account_id=$1 AND key LIKE 'host\\_%'",
        )
        .bind(account)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        let value = |name: &str| rows.get(name).map(String::as_str);
        let number = |name, usual| {
            value(name)
                .and_then(|text| text.parse().ok())
                .unwrap_or(usual)
        };
        let own = |name: &str| value(name).map(str::to_owned);
        let place = own("host_place").and_then(|id| {
            Some(Place {
                id,
                name: own("host_place_name")?,
                region: own("host_place_region"),
                country: own("host_place_country"),
            })
        });
        let spot = value("host_place_spot").and_then(|spot| {
            let (north, east) = spot.split_once(' ')?;
            Some((north.parse().ok()?, east.parse().ok()?))
        });
        let character = character(value("host_character")).code;
        let chosen = own("host_voice");
        let choice = voices::Choice::of(settings, character, chosen.as_deref());
        let voice_list = voices::list(settings);
        Ok(Self {
            on: value("host_on") == Some("true"),
            songs_from: number("host_from", 5),
            songs_to: number("host_to", 8),
            voice: choice.voices[0].clone(),
            voice_fits: chosen.is_none(),
            voice_chosen: chosen,
            voice_suggested: choice.usual.clone(),
            voice_problem: choice.problem.clone(),
            language: value("host_language").map(str::to_owned),
            voices: voice_list.iter().map(|voice| voice.name.clone()).collect(),
            voice_list,
            character,
            choice,
            characters: CHARACTERS.iter().map(|one| one.code).collect(),
            spot: spot.filter(|_| place.is_some()),
            place,
        })
    }
}

/// The one that was chosen, or the usual one.
fn character(code: Option<&str>) -> &'static Character {
    code.and_then(script::character).unwrap_or(&CHARACTERS[0])
}

async fn read(session: Session, State(pool): State<PgPool>) -> Result<Json<View>, ApiError> {
    let settings = Settings::read(&pool).await?;
    let view = View::of(&pool, &settings, session.user).await?;
    if settings.on {
        // For the next time: nobody waits for the provider here.
        tokio::spawn(async move { voices::ask(&settings, false).await });
    }
    Ok(Json(view))
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

// Speaking costs money, so a personal token cannot turn it on.
async fn set(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(data): Json<Choice>,
) -> Result<Json<View>, ApiError> {
    let voice = data.voice.map(|voice| voice.trim().to_owned());
    let sound = 1 <= data.songs_from
        && data.songs_from <= data.songs_to
        && data.songs_to <= MOST_SONGS
        && voice.as_deref().is_none_or(voices::sound)
        && data.language.as_deref().is_none_or(language)
        && data
            .character
            .as_deref()
            .is_none_or(|code| script::character(code).is_some());
    if !sound {
        return Err(invalid());
    }
    let mut values = vec![
        ("host_on", Some(data.on.to_string())),
        ("host_from", Some(data.songs_from.to_string())),
        ("host_to", Some(data.songs_to.to_string())),
        ("host_voice", voice),
        ("host_language", data.language),
    ];
    if let Some(code) = data.character {
        values.push(("host_character", Some(code)));
    }
    let mut tx = pool.begin().await?;
    if let Some(id) = data.place {
        let now: Option<String> =
            sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key='host_place'")
                .bind(session.user)
                .fetch_optional(&mut *tx)
                .await?;
        if id != now {
            let town = match &id {
                Some(id) => Some(weather::town(id).ok_or_else(invalid)?),
                None => None,
            };
            values.extend(place_values(town));
        }
    }
    for (key, value) in values {
        match value {
            Some(value) => sqlx::query(
                "INSERT INTO config(account_id,key,value) VALUES($1,$2,$3)
                 ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
            )
            .bind(session.user)
            .bind(key)
            .bind(value),
            None => sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=$2")
                .bind(session.user)
                .bind(key),
        }
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let settings = Settings::read(&pool).await?;
    Ok(Json(View::of(&pool, &settings, session.user).await?))
}

fn place_values(town: Option<Town>) -> [(&'static str, Option<String>); 5] {
    let (place, spot) = town.map(|town| (town.place, town.spot)).unzip();
    let place = |of: fn(Place) -> Option<String>| place.clone().and_then(of);
    [
        ("host_place", place(|place| Some(place.id))),
        ("host_place_name", place(|place| Some(place.name))),
        ("host_place_region", place(|place| place.region)),
        ("host_place_country", place(|place| place.country)),
        (
            "host_place_spot",
            spot.map(|(north, east)| format!("{north} {east}")),
        ),
    ]
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "HostPlaceSearch")]
struct Search {
    /// The beginning of its name, 2 to 60 characters.
    q: String,
    /// A code such as `da`: the names come in this language, where there is one.
    language: String,
}

#[derive(Serialize, JsonSchema)]
struct Places {
    /// At most ten.
    items: Vec<Place>,
}

async fn places(
    session: Session,
    State(pool): State<PgPool>,
    Query(search): Query<Search>,
) -> Result<Json<Places>, ApiError> {
    let name = facts::line(&search.q);
    if !(2..=60).contains(&name.chars().count()) || !language(&search.language) {
        return Err(invalid());
    }
    may_choose(&pool, &session).await?;
    let found = weather::search(session.user, &name, &search.language)
        .await
        .ok_or_else(|| conflict("places_unreachable"))?;
    Ok(Json(Places {
        items: found.into_iter().map(|town| town.place).collect(),
    }))
}

/// The settings for an account that can use the host. Next to them why nothing
/// new can be asked now: what is there already can still be used.
async fn may_choose(
    pool: &PgPool,
    session: &Session,
) -> Result<(Settings, Option<Trouble>), ApiError> {
    let chosen = Chosen::read(pool, session).await?;
    let settings = Settings::read(pool).await?;
    let mut trouble = chosen.trouble(pool, session, &settings, Task::Host).await?;
    // It needs both: one to write and one to speak.
    if trouble.is_none() && !settings.has(Task::HostWords) {
        trouble = Some(Trouble::Off);
    }
    match trouble {
        Some(trouble @ (Trouble::NotAllowed | Trouble::OffForAccount | Trouble::Off)) => {
            Err(refused(trouble))
        }
        trouble => Ok((settings, trouble)),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "BreakWish")]
struct Wish {
    /// The song before the break, or null.
    after: Option<Uuid>,
    /// The song that comes next.
    before: Uuid,
    /// The language of the app, for an account that chose none for the host.
    language: String,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "RadioBreak")]
struct Break {
    id: Uuid,
    /// What is said.
    text: String,
    /// Resolve against the server origin. It needs no other sign-in, and works
    /// for an hour after the break was made.
    url: String,
    /// The length of the sound, when it is known.
    duration_ms: Option<i64>,
    /// Always true. A client has to show that the voice is made by AI.
    ai_voice: bool,
}

const WEATHER: &str = "weather";

/// Two songs, and how it is said.
#[derive(Clone, PartialEq)]
struct Between {
    after: Option<Uuid>,
    before: Uuid,
    voice: String,
    language: String,
    character: &'static str,
}

/// Something that the host said in a session.
struct Told {
    account: Uuid,
    session: Uuid,
    /// What the account could open and send then.
    leave: String,
    at: Instant,
    text: String,
    /// The facts that it told.
    facts: Vec<String>,
    /// Its way to begin, of `ANGLES`.
    angle: usize,
    /// Whether the weather was among its facts.
    weather: bool,
}

struct Made {
    account: Uuid,
    at: Instant,
    /// Of the ticket.
    digest: Vec<u8>,
    one: Break,
    sound: Bytes,
}

impl Made {
    /// Give it an address with a ticket, for this account.
    fn new(account: Uuid, spoken: Spoken) -> Self {
        let (id, ticket) = (Uuid::new_v4(), token());
        let one = Break {
            id,
            text: spoken.text,
            url: format!("/v1/assistant/breaks/{id}/sound?ticket={ticket}"),
            duration_ms: spoken.duration_ms,
            ai_voice: true,
        };
        Self {
            account,
            at: Instant::now(),
            digest: digest(&ticket),
            one,
            sound: spoken.sound,
        }
    }
}

#[derive(Default)]
struct Studio {
    made: Vec<(Between, Made)>,
    told: Vec<Told>,
    /// Samples of voices that somebody listens to.
    samples: Vec<Made>,
    /// When a new sample was asked for, in the last hour.
    sampled: Vec<(Uuid, Instant)>,
    /// The accounts for which one is made now.
    busy: Vec<Uuid>,
    /// When a request was sent, for the last hour.
    asked: Vec<(Uuid, Instant)>,
}

static STUDIO: LazyLock<Mutex<Studio>> = LazyLock::new(Default::default);

fn studio() -> MutexGuard<'static, Studio> {
    STUDIO.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Studio {
    /// The break that is there already, or nothing: then it is to be made.
    fn turn(
        &mut self,
        account: Uuid,
        between: &Between,
        now: Instant,
    ) -> Result<Option<Break>, &'static str> {
        self.made.retain(|(_, made)| now - made.at < KEPT);
        self.asked.retain(|(_, at)| now - *at < KEPT);
        if let Some((_, made)) = self
            .made
            .iter()
            .find(|(of, made)| made.account == account && of == between)
        {
            return Ok(Some(made.one.clone()));
        }
        if self.busy.contains(&account) {
            return Err("host_busy");
        }
        let own = self.asked.iter().filter(|(of, _)| *of == account);
        if own.count() >= MOST_AN_HOUR {
            return Err("host_resting");
        }
        self.busy.push(account);
        self.asked.push((account, now));
        Ok(None)
    }

    /// What was said in this session, the last one at the end. Nothing of the
    /// time when the account could open or send something else.
    fn told(
        &mut self,
        account: Uuid,
        session: Uuid,
        leave: &str,
        now: Instant,
    ) -> impl Iterator<Item = &Told> {
        self.told.retain(|told| {
            now - told.at < AWAY && (told.account != account || told.leave == leave)
        });
        self.told.iter().filter(move |told| told.session == session)
    }

    fn tell(&mut self, told: Told) {
        let session = told.session;
        self.told.push(told);
        let own = self.told.iter().filter(|told| told.session == session);
        if own.count() > REMEMBERED
            && let Some(first) = self.told.iter().position(|told| told.session == session)
        {
            self.told.remove(first);
        }
    }

    fn keep(&mut self, between: Between, made: Made) {
        if self.made.len() >= MOST_KEPT {
            self.made.remove(0);
        }
        self.made.push((between, made));
    }

    /// Whether the account may have another new sample now.
    fn sample(&mut self, account: Uuid, now: Instant) -> Result<(), &'static str> {
        self.sampled.retain(|(_, at)| now - *at < KEPT);
        let own = self.sampled.iter().filter(|(of, _)| *of == account);
        if own.count() >= MOST_SAMPLES {
            return Err("host_resting");
        }
        self.sampled.push((account, now));
        Ok(())
    }

    fn all(&self) -> impl Iterator<Item = &Made> {
        self.made.iter().map(|(_, made)| made).chain(&self.samples)
    }

    fn play(&mut self, sample: Made) {
        self.samples.retain(|made| made.at.elapsed() < KEPT);
        if self.samples.len() >= MOST_KEPT {
            self.samples.remove(0);
        }
        self.samples.push(sample);
    }
}

/// Whether the next break can have the weather, after these.
fn may_have_weather<'a>(told: impl Iterator<Item = &'a Told>, now: Instant) -> bool {
    let times: Vec<Option<Instant>> = told.map(|told| told.weather.then_some(told.at)).collect();
    times.len() >= NO_WEATHER_IN && times.iter().flatten().all(|at| now - *at >= DRY)
}

/// The account sends nothing any more, so the host remembers nothing of it.
pub(super) fn forget(account: Uuid) {
    let mut studio = studio();
    studio.told.retain(|told| told.account != account);
    studio.made.retain(|(_, made)| made.account != account);
}

/// Lets the account ask again, however the work ends.
struct Busy(Uuid);

impl Drop for Busy {
    fn drop(&mut self) {
        studio().busy.retain(|account| *account != self.0);
    }
}

fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

async fn speak(
    session: Session,
    State(pool): State<PgPool>,
    Json(wish): Json<Wish>,
) -> Result<Json<Break>, ApiError> {
    if !language(&wish.language) {
        return Err(invalid());
    }
    let (settings, trouble) = may_choose(&pool, &session).await?;
    if let Some(trouble) = trouble {
        return Err(refused(trouble));
    }
    let host = View::of(&pool, &settings, session.user).await?;
    if !host.on {
        return Err(conflict("host_off"));
    }
    let history = Chosen::read(&pool, &session).await?.history;
    let (account, session_id) = (session.user, session.id);
    let leave = leave(&pool, account, history).await?;
    let caller = Caller {
        session,
        change: Change::None,
        history,
    };
    let next = Song::read(&pool, &caller, wish.before).await?;
    let last = match wish.after {
        Some(id) => Some(Song::read(&pool, &caller, id).await?),
        None => None,
    };
    if script::room(next.duration_ms).is_none() {
        return Err(conflict("song_short"));
    }
    let between = Between {
        after: wish.after,
        before: wish.before,
        voice: host.choice.wanted.clone(),
        language: host.language.clone().unwrap_or(wish.language),
        character: host.character,
    };
    let now = Instant::now();
    if let Some(one) = studio().turn(account, &between, now).map_err(conflict)? {
        return Ok(Json(one));
    }
    // When the client goes away, all of this ends: the account can ask again,
    // and the voice is not paid for the rest.
    let _busy = Busy(account);
    let mut said = Vec::new();
    let mut angles = Vec::new();
    let mut before = HashSet::new();
    for told in studio().told(account, session_id, &leave, now) {
        said.push(told.text.clone());
        angles.push(told.angle);
        before.extend(told.facts.iter().cloned());
    }
    let dry = !may_have_weather(studio().told(account, session_id, &leave, now), now);
    let (clock, facts) = gather(
        &pool,
        account,
        history,
        &host,
        (last.as_ref(), &next),
        &before,
        dry,
    )
    .await?;
    let weather = facts.iter().any(|fact| fact.key == WEATHER);
    let data = json!({
        "just_played": last.as_ref().map(Song::named),
        "next": next.named(),
        "now": facts::moment(Utc::now().with_timezone(&clock)),
        "facts": facts.iter().map(|fact| fact.text.as_str()).collect::<Vec<_>>(),
        "your_last_breaks": said,
    });
    let angle = script::angle(&angles, OsRng.next_u32());
    let script = Script {
        character: character(Some(host.character)),
        voices: &host.choice.voices,
        language: &between.language,
        angle: ANGLES[angle],
        introduce: said.is_empty(),
        duration_ms: next.duration_ms,
    };
    let spoken = script
        .make(&pool, &settings, &data)
        .await
        .map_err(refused)?;
    // One that told none of them did not want the first one.
    let mut used: Vec<usize> = spoken.used.clone();
    if !used.iter().any(|at| *at < facts.len()) {
        used = vec![0];
    }
    let told = used
        .iter()
        .filter_map(|at| facts.get(*at))
        // The weather has a rule of its own.
        .filter(|fact| fact.key != WEATHER)
        .map(|fact| fact.key.clone())
        .collect();
    let made = Made::new(account, spoken);
    let one = made.one.clone();
    let mut studio = studio();
    studio.tell(Told {
        account,
        session: session_id,
        leave,
        at: Instant::now(),
        text: one.text.clone(),
        facts: told,
        angle,
        weather,
    });
    studio.keep(between, made);
    Ok(Json(one))
}

/// The clock of the listener, and what can be told.
async fn gather(
    pool: &PgPool,
    account: Uuid,
    history: bool,
    host: &View,
    (last, next): (Option<&Song>, &Song),
    before: &HashSet<String>,
    dry: bool,
) -> sqlx::Result<(FixedOffset, Vec<facts::Fact>)> {
    let weather = match (&host.place, host.spot) {
        (Some(place), Some(spot)) => weather::weather(&place.name, spot).await,
        _ => None,
    };
    let clock = weather
        .as_ref()
        .map_or_else(|| *Local::now().offset(), |weather| weather.clock);
    let now = Utc::now().with_timezone(&clock);
    let mut known = facts::known(pool, account, history, last, next, now).await?;
    if let Some(weather) = weather
        && !dry
    {
        known.push(fact(WEATHER, 10, weather.text));
    }
    Ok((clock, facts::choose(known, before, || OsRng.next_u32())))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "VoiceWish")]
struct SampleWish {
    /// One of `voices` of the radio host, or any other name. No other voice
    /// speaks in its place.
    voice: String,
    /// A code such as `da`.
    language: String,
    /// One of `characters`. Left out, it is the first.
    #[serde(default)]
    character: Option<String>,
}

// Speaking costs money, and the host need not be on. So not for a personal token.
async fn sample(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(wish): Json<SampleWish>,
) -> Result<Json<Break>, ApiError> {
    let voices = [wish.voice.trim().to_owned()];
    if !voices::sound(&voices[0]) || !language(&wish.language) {
        return Err(invalid());
    }
    let place: usize = voices[0].bytes().map(usize::from).sum();
    let character = match wish.character.as_deref() {
        Some(code) => script::character(code).ok_or_else(invalid)?,
        None => &CHARACTERS[0],
    };
    // With any other trouble, a sample that was paid for still plays.
    let (settings, trouble) = may_choose(&pool, &session).await?;
    let account = session.user;
    let work = tokio::spawn(async move {
        let script = Script {
            character,
            voices: &voices,
            language: &wish.language,
            // Each voice begins in its own way.
            angle: ANGLES[place % ANGLES.len()],
            introduce: true,
            duration_ms: None,
        };
        let data = invented();
        let words = settings.model(Task::HostWords).id;
        let key = SampleKey {
            voice: voices[0].clone(),
            language: wish.language.clone(),
            character: character.code,
            model: settings.model(Task::Host).id,
            request: digest(&format!("{words}\n{}", script.shape(&data))),
        };
        let mut kept = key.read(&pool).await?;
        let _turn;
        if kept.is_none() {
            if let Some(trouble) = trouble {
                return Err(refused(trouble));
            }
            _turn = MAKING[place % MAKING.len()].lock().await;
            kept = key.read(&pool).await?;
        }
        let spoken = match kept {
            Some(kept) => kept,
            None => {
                studio().sample(account, Instant::now()).map_err(conflict)?;
                let made = script.make(&pool, &settings, &data).await;
                let made = made.map_err(|trouble| match trouble {
                    Trouble::VoiceRefused => {
                        let said = voices::refusal(&settings, &key.model, &key.voice);
                        refused(trouble).about(said.unwrap_or_default())
                    }
                    trouble => refused(trouble),
                })?;
                key.keep(&pool, &made).await?;
                made
            }
        };
        let made = Made::new(account, spoken);
        let one = made.one.clone();
        studio().play(made);
        Ok(one)
    });
    let one = work
        .await
        .unwrap_or_else(|_| Err(refused(Trouble::Failed)))?;
    Ok(Json(one))
}

/// Two songs that do not exist, so that a sample tells nothing about anybody.
fn invented() -> Value {
    json!({
        "just_played": {"title": "Lamps on Harbour Road", "artist": "The Velvet Ferries",
            "album": "Night Timetable", "year": 2009},
        "next": {"title": "Slow Tram Home", "artist": "Mira Holt", "album": "Tides of Tin", "year": 2016},
        "facts": [
            "The Velvet Ferries met in the queue of a post office.",
            "Mira Holt recorded Tides of Tin in a lighthouse.",
            "Mira Holt also plays the tuba.",
            "The Velvet Ferries have had seven drummers.",
        ],
    })
}

/// What a sample is kept by.
struct SampleKey {
    voice: String,
    language: String,
    character: &'static str,
    model: String,
    /// Of all that is sent. Other words make a new sample.
    request: Vec<u8>,
}

impl SampleKey {
    async fn read(&self, pool: &PgPool) -> sqlx::Result<Option<Spoken>> {
        let row: Option<(String, Option<i64>, Vec<u8>)> = sqlx::query_as(
            "SELECT said,duration_ms,sound FROM host_samples
             WHERE voice=$1 AND language=$2 AND character=$3 AND model=$4 AND request=$5",
        )
        .bind(&self.voice)
        .bind(&self.language)
        .bind(self.character)
        .bind(&self.model)
        .bind(&self.request)
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(text, duration_ms, sound)| Spoken {
            text,
            used: Vec::new(),
            duration_ms,
            sound: sound.into(),
        }))
    }

    async fn keep(&self, pool: &PgPool, spoken: &Spoken) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO host_samples(voice,language,character,model,request,said,duration_ms,sound)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT(voice,language,character,model) DO UPDATE SET request=excluded.request,
                 said=excluded.said,duration_ms=excluded.duration_ms,sound=excluded.sound,made_at=now()",
        )
        .bind(&self.voice)
        .bind(&self.language)
        .bind(self.character)
        .bind(&self.model)
        .bind(&self.request)
        .bind(&spoken.text)
        .bind(spoken.duration_ms)
        .bind(&spoken.sound[..])
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[derive(Deserialize, JsonSchema)]
struct BreakAccess {
    ticket: String,
}

async fn sound(
    State(pool): State<PgPool>,
    Path(of): Path<Identity>,
    Query(BreakAccess { ticket }): Query<BreakAccess>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let digest = digest(&ticket);
    let (account, sound) = studio()
        .all()
        .find(|made| made.one.id == of.id && made.digest == digest && made.at.elapsed() < KEPT)
        .map(|made| (made.account, made.sound.clone()))
        .ok_or_else(hidden)?;
    let open: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM accounts WHERE id=$1 AND NOT disabled)")
            .bind(account)
            .fetch_one(&pool)
            .await?;
    if !open {
        return Err(hidden());
    }
    // The player of Apple asks for parts.
    let size = sound.len() as u64;
    let common = [
        (header::CONTENT_TYPE, "audio/mpeg"),
        (header::ACCEPT_RANGES, "bytes"),
        (header::CACHE_CONTROL, "private, no-store"),
    ];
    let Some(asked) = headers.get(header::RANGE) else {
        return Ok((common, sound).into_response());
    };
    Ok(match asked.to_str().ok().and_then(|v| range(v, size)) {
        Some((from, to)) => (
            StatusCode::PARTIAL_CONTENT,
            common,
            [(header::CONTENT_RANGE, format!("bytes {from}-{to}/{size}"))],
            sound.slice(from as usize..=to as usize),
        )
            .into_response(),
        None => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{size}"))],
        )
            .into_response(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spoken() -> Spoken {
        Spoken {
            text: "Hi".into(),
            used: Vec::new(),
            duration_ms: None,
            sound: Bytes::new(),
        }
    }

    #[test]
    fn a_break_is_paid_once_and_not_without_end() {
        let (account, now) = (Uuid::new_v4(), Instant::now());
        let between = |n| Between {
            after: None,
            before: Uuid::from_u128(n),
            voice: "marin".into(),
            language: "da".into(),
            character: "cheeky",
        };
        let mut studio = Studio::default();
        let new = |turn| matches!(turn, Ok(None));
        assert!(new(studio.turn(account, &between(0), now)));
        assert_eq!(
            studio.turn(account, &between(1), now).err(),
            Some("host_busy")
        );
        assert!(new(studio.turn(Uuid::new_v4(), &between(0), now)));
        studio.busy.clear();
        studio.keep(between(0), Made::new(account, spoken()));
        assert!(matches!(
            studio.turn(account, &between(0), now),
            Ok(Some(_))
        ));
        for n in 1..MOST_AN_HOUR as u128 {
            assert!(new(studio.turn(account, &between(n), now)), "{n}");
            studio.busy.clear();
        }
        let last = studio.turn(account, &between(99), now);
        assert_eq!(last.err(), Some("host_resting"));
        assert!(new(studio.turn(account, &between(99), now + KEPT)));
        // Samples have a number of their own.
        for _ in 0..MOST_SAMPLES {
            assert!(studio.sample(account, now).is_ok());
        }
        assert_eq!(studio.sample(account, now), Err("host_resting"));
        assert!(studio.sample(Uuid::new_v4(), now).is_ok());
        assert!(studio.sample(account, now + KEPT).is_ok());
    }

    #[test]
    fn the_weather_comes_once_an_hour_and_not_at_once() {
        let now = Instant::now();
        let told = |weather: bool| Told {
            account: Uuid::nil(),
            session: Uuid::nil(),
            leave: String::new(),
            at: now,
            text: String::new(),
            facts: Vec::new(),
            angle: 0,
            weather,
        };
        let may = |told: &[Told], later| may_have_weather(told.iter(), now + later);
        let soon = Duration::from_secs(60);
        assert!(!may(&[], soon));
        assert!(!may(&[told(false)], soon));
        assert!(may(&[told(false), told(false)], soon));
        let after = [told(false), told(false), told(true), told(false)];
        assert!(!may(&after, soon));
        assert!(may(&after, DRY));
    }

    #[test]
    fn the_host_remembers_one_session_while_nothing_changed() {
        let (account, session, now) = (Uuid::new_v4(), Uuid::new_v4(), Instant::now());
        let mut studio = Studio::default();
        for n in 0..REMEMBERED + 3 {
            studio.tell(Told {
                account,
                session,
                leave: "a".into(),
                at: now,
                text: n.to_string(),
                facts: Vec::new(),
                angle: 0,
                weather: false,
            });
        }
        let said: Vec<String> = studio
            .told(account, session, "a", now)
            .map(|told| told.text.clone())
            .collect();
        assert_eq!((said.len(), said[0].as_str()), (REMEMBERED, "3"));
        let mut count = |session, leave, now| studio.told(account, session, leave, now).count();
        assert_eq!(count(Uuid::new_v4(), "a", now), 0);
        assert_eq!(count(session, "a", now), REMEMBERED);
        // The history was turned off, or a library is gone.
        assert_eq!(count(session, "b", now), 0);
        assert_eq!(count(session, "a", now), 0);
    }
}
