//! Mixes made for one account that change over time: genres, moods, decades,
//! artists and groups of similar sound.
//!
//! A mix lasts a day or a week in UTC. Its songs are chosen once and kept in
//! the database, so a reload or a restart shows the same mix. The choice
//! is seeded by account, mix and period. Each read checks grants, files and
//! thumbs down again, so a mix never offers a song the account may not play.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use chrono::{DateTime, Datelike, Days, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ApiError,
    flow::{self, Flow},
    lists, mixes,
    reasons::{Heard, Reason},
    same_song::nobody,
    search, snapshot,
};
use crate::http::say::{Say, SayValue};

/// Songs in a full mix.
const SIZE: usize = 50;
/// A smaller mix is not worth showing.
const MIN_SONGS: usize = 15;
/// A mix keeps showing after a few of its songs left it.
pub(super) const MIN_SHOWN: usize = 10;
const MIN_ARTISTS: usize = 3;
/// Songs one artist may hold in a mix of many artists.
const PER_ARTIST: usize = 5;
/// Songs considered for one mix before files and duplicates are checked.
const POOL: usize = 200;
/// Songs whose sound describes the listener, or a sample of the library.
const TASTE_SONGS: usize = 240;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum MixKind {
    Daily,
    Favorites,
    Rediscover,
    Discovery,
    Genre,
    Mood,
    Decade,
    Artist,
    Sound,
    Unplayed,
    Fresh,
    Surprise,
    /// For this time of the day. Listed only when the client sends its clock.
    Moment,
    /// What this account and another one play. Both have agreed to it.
    Blend,
}

impl MixKind {
    /// The name as it is kept and sent.
    pub(super) fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|name| name.as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    fn weekly(self) -> bool {
        matches!(
            self,
            Self::Decade | Self::Artist | Self::Sound | Self::Fresh
        )
    }
}

#[derive(Clone)]
pub(super) struct Made {
    pub(super) id: String,
    pub(super) kind: MixKind,
    pub(super) title: String,
    pub(super) description: String,
    pub(super) about: Option<Vec<String>>,
    pub(super) personal: Option<bool>,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) songs: Vec<Uuid>,
    /// Why each song is there. Empty for a mix that was read back.
    why: Vec<Option<Reason>>,
}

impl Made {
    /// A kept list. None for a kind that this server does not know.
    pub(super) fn kept(row: lists::List) -> Option<Self> {
        Some(Self {
            kind: serde_json::from_value(row.kind.into()).ok()?,
            id: row.mix,
            title: row.title,
            description: row.description,
            about: row.about,
            personal: row.personal,
            expires_at: row.expires_at,
            songs: row.songs,
            why: Vec::new(),
        })
    }
}

/// The title and the description of a mix for other languages, from what is
/// kept beside them.
pub(super) fn said(
    kind: MixKind,
    about: Option<&[String]>,
    personal: Option<bool>,
) -> (Option<Say>, Option<Say>) {
    let (Some(about), Some(personal)) = (about, personal) else {
        return (None, None);
    };
    let pick = |played, here| if personal { played } else { here };
    let both = |title, description, name, value: SayValue| {
        (
            Some(Say::one(title, name, value.clone())),
            Some(Say::one(description, name, value)),
        )
    };
    match (kind, about) {
        (MixKind::Genre, [genre]) => both(
            "genre_mix",
            pick("genre_you_play", "genre_in_library"),
            "genre",
            genre.as_str().into(),
        ),
        (MixKind::Decade, [decade]) => match decade.parse::<i64>() {
            Ok(decade) => both(
                "decade_mix",
                pick("decade_you_play", "decade_in_library"),
                "decade",
                decade.into(),
            ),
            Err(_) => (None, None),
        },
        (MixKind::Artist, [artist]) => both(
            "artist_and_more",
            pick("artist_you_play", "artist_in_library"),
            "artist",
            artist.as_str().into(),
        ),
        (MixKind::Moment, [part, genre]) => (
            Some(Say::one(
                match part.as_str() {
                    "night" => "genre_tonight",
                    "morning" => "genre_this_morning",
                    "afternoon" => "genre_this_afternoon",
                    _ => "genre_this_evening",
                },
                "genre",
                genre.as_str(),
            )),
            Some(Say::one("genre_at_this_time", "genre", genre.as_str())),
        ),
        (MixKind::Blend, [name]) => (
            Some(Say::one("you_and_person", "person", name.as_str())),
            Some(Say::one("songs_you_both_play", "person", name.as_str())),
        ),
        // The title of a mood is fixed.
        (MixKind::Mood, [mood]) => (
            None,
            Some(Say::one(
                pick("mood_you_play", "mood_in_library"),
                "mood",
                mood.as_str(),
            )),
        ),
        (MixKind::Sound, [style, artists @ ..]) => (
            Some(Say::one(
                pick("your_style", "style_corner"),
                "style",
                style.as_str(),
            )),
            (!artists.is_empty()).then(|| Say {
                code: pick("sounds_like_you_play", "sounds_like"),
                values: ["artist", "second_artist"]
                    .into_iter()
                    .zip(artists.iter().map(|name| name.as_str().into()))
                    .collect(),
            }),
        ),
        _ => (None, None),
    }
}

struct Stored {
    /// When the next mix ends and the set is completed again.
    until: DateTime<Utc>,
    /// How often the account asked for a new set. It changes every draw.
    turn: u32,
    mixes: Vec<Made>,
    made_at: HashMap<String, DateTime<Utc>>,
}

fn midnight(date: chrono::NaiveDate) -> DateTime<Utc> {
    date.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// The end of the current day.
pub(super) fn day_end(now: DateTime<Utc>) -> DateTime<Utc> {
    ends(now).0
}

/// The end of the current day, and of the current week on Monday.
fn ends(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let today = now.date_naive();
    let monday = 7 - u64::from(today.weekday().num_days_from_monday());
    (
        midnight(today + Days::new(1)),
        midnight(today + Days::new(monday)),
    )
}

/// One set is made at a time, for all accounts.
static BUILDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The shortest time between two requests of one account for a new set.
const REFRESH_WAIT: Duration = Duration::from_secs(60);

type RefreshByAccount = HashMap<Uuid, (bool, Option<Instant>)>;
/// Accounts that asked for a new set: whether it is being made, and when the
/// last one was.
static REFRESHED: LazyLock<Mutex<RefreshByAccount>> = LazyLock::new(Default::default);

struct Refreshing(Uuid, bool);

impl Refreshing {
    fn take(user: Uuid) -> Result<Self, ApiError> {
        let busy = |code| ApiError::new(StatusCode::TOO_MANY_REQUESTS, code);
        let mut all = REFRESHED.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|_, (running, last)| {
            *running || last.is_some_and(|at| at.elapsed() < REFRESH_WAIT)
        });
        match all.get(&user) {
            Some((true, _)) => Err(busy("busy")),
            Some(_) => Err(busy("too_soon")),
            None => {
                all.insert(user, (true, None));
                Ok(Self(user, false))
            }
        }
    }
}

impl Drop for Refreshing {
    fn drop(&mut self) {
        let mut all = REFRESHED.lock().unwrap_or_else(|e| e.into_inner());
        // A request that made nothing can be sent again at once.
        if self.1 {
            all.insert(self.0, (false, Some(Instant::now())));
        } else {
            all.remove(&self.0);
        }
    }
}

pub(super) async fn granted(pool: &PgPool, user: Uuid) -> Result<Vec<Uuid>, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT l.id FROM library_access g JOIN libraries l ON l.id = g.library_id
         WHERE g.account_id = $1 AND l.kind = 'music' AND l.removed_at IS NULL ORDER BY l.id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?)
}

/// The kept set, unless there is none or the granted libraries changed.
async fn stored(pool: &PgPool, user: Uuid, libraries: &[Uuid]) -> sqlx::Result<Option<Stored>> {
    let rows = lists::made(pool, user).await?;
    if rows.is_empty() || rows.iter().any(|row| row.libraries != libraries) {
        return Ok(None);
    }
    let until = rows
        .iter()
        .map(|row| row.renew_at)
        .min()
        .unwrap_or_default();
    let turn = rows.iter().map(|row| row.turn).max().unwrap_or_default() as u32;
    let made_at = rows
        .iter()
        .map(|row| (row.mix.clone(), row.made_at))
        .collect();
    let mixes = rows.into_iter().filter_map(Made::kept).collect();
    Ok(Some(Stored {
        until,
        turn,
        mixes,
        made_at,
    }))
}

/// Accounts whose set is being drawn, and how many draws wait for it.
static DRAWING: LazyLock<Mutex<HashMap<Uuid, u32>>> = LazyLock::new(Default::default);

/// Accounts whose last draw failed or found nothing, and when. They wait
/// before the next one, so that a client that asks again sees it end.
static NOTHING: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Default::default);
const NOTHING_WAIT: Duration = Duration::from_secs(300);

/// Whether a new set is on its way for this account.
pub(super) fn drawing(user: Uuid) -> bool {
    DRAWING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&user)
}

/// Counts one draw for as long as it lives.
struct Drawing(Uuid);

impl Drawing {
    /// Join the draws of this account. With `alone`, only when none is under way.
    fn start(user: Uuid, alone: bool) -> Option<Self> {
        let mut all = DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        if alone && all.contains_key(&user) {
            return None;
        }
        *all.entry(user).or_default() += 1;
        Some(Self(user))
    }
}

impl Drop for Drawing {
    fn drop(&mut self) {
        let mut all = DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = all.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                all.remove(&self.0);
            }
        }
    }
}

/// This account's mixes as they are kept. An ended set is completed outside
/// the request, so the answer may still be yesterday's, or none at first.
pub(super) async fn current(pool: &PgPool, user: Uuid) -> Result<Vec<Made>, ApiError> {
    let libraries = granted(pool, user).await?;
    let stored = stored(pool, user, &libraries).await?;
    if stored.as_ref().is_none_or(|set| set.until <= Utc::now())
        && !libraries.is_empty()
        && !NOTHING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&user)
            .is_some_and(|at| at.elapsed() < NOTHING_WAIT)
        && let Some(drawing) = Drawing::start(user, true)
    {
        let pool = pool.clone();
        tokio::spawn(async move {
            if complete(&pool, user, false).await.is_err() {
                tracing::warn!(account = %user, "could not draw the account's mixes");
            }
            drop(drawing);
        });
    }
    Ok(stored.map(|set| set.mixes).unwrap_or_default())
}

/// Complete an ended set, or with `renew` replace every mix, the weekly too.
async fn complete(pool: &PgPool, user: Uuid, renew: bool) -> Result<(), ApiError> {
    let _building = BUILDING.lock().await;
    let libraries = granted(pool, user).await?;
    let now = Utc::now();
    let old = stored(pool, user, &libraries).await?;
    if !renew && old.as_ref().is_some_and(|old| old.until > now) {
        return Ok(());
    }
    // A failed draw leaves the mark; a set with mixes takes it away.
    NOTHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(user, Instant::now());
    let turn = old
        .as_ref()
        .map_or(0, |old| old.turn)
        .wrapping_add(u32::from(renew));
    let (kept, made_at): (Vec<Made>, HashMap<String, DateTime<Utc>>) =
        old.filter(|_| !renew).map_or_else(Default::default, |old| {
            let kept = old
                .mixes
                .into_iter()
                .filter(|mix| mix.kind.weekly() && mix.expires_at > now)
                .collect();
            (kept, old.made_at)
        });
    if !make(pool, user, libraries, kept, made_at, turn, now)
        .await?
        .is_empty()
    {
        NOTHING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&user);
    }
    Ok(())
}

/// Draw every mix anew, outside the request. The answer is the set as it was.
pub(super) async fn refresh(pool: &PgPool, user: Uuid) -> Result<Vec<Made>, ApiError> {
    let slot = Refreshing::take(user)?;
    let libraries = granted(pool, user).await?;
    // The ranked lists are drawn anew when they are next opened.
    sqlx::query(
        "UPDATE lists SET renew_at=now()
         WHERE origin='mix' AND account_id=$1 AND mix_key IN (SELECT unnest($2::text[]))",
    )
    .bind(user)
    .bind(lists::ranked_ids())
    .execute(pool)
    .await?;
    let old = stored(pool, user, &libraries).await?;
    let drawing = Drawing::start(user, false);
    let owned = pool.clone();
    tokio::spawn(async move {
        // The whole guard moves in. A copy of its flag alone would free the
        // slot as soon as the answer left.
        let mut slot = slot;
        match complete(&owned, user, true).await {
            Ok(()) => slot.1 = true,
            Err(_) => tracing::warn!(account = %user, "could not renew the account's mixes"),
        }
        drop(drawing);
    });
    Ok(old.map(|set| set.mixes).unwrap_or_default())
}

/// Shortly after each midnight, complete the sets of those who listen, one
/// after the other, so that nobody waits for it in the morning.
pub(super) async fn keep(pool: PgPool, stop: CancellationToken) {
    loop {
        let now = Utc::now();
        let wait = (ends(now).0 - now).to_std().unwrap_or_default() + Duration::from_secs(60);
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(wait) => {}
        }
        let listeners: sqlx::Result<Vec<Uuid>> = sqlx::query_scalar(
            "SELECT a.id FROM accounts a
             WHERE EXISTS (SELECT FROM lists l WHERE l.origin='mix' AND l.account_id=a.id)
               AND EXISTS (SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=a.id
                           AND p.last_played_at>now()-interval '3 days')",
        )
        .fetch_all(&pool)
        .await;
        let listeners = match listeners {
            Ok(listeners) => listeners,
            Err(error) => {
                tracing::warn!(%error, "could not list who listens");
                continue;
            }
        };
        for user in listeners {
            let Some(drawing) = Drawing::start(user, true) else {
                continue;
            };
            tokio::select! {
                () = stop.cancelled() => return,
                done = complete(&pool, user, false) => {
                    if done.is_err() {
                        tracing::warn!(account = %user, "could not draw an account's mixes");
                    }
                }
            }
            drop(drawing);
        }
    }
}

/// Make and keep a set. The caller holds [`BUILDING`].
async fn make(
    pool: &PgPool,
    user: Uuid,
    libraries: Vec<Uuid>,
    kept: Vec<Made>,
    made_at: HashMap<String, DateTime<Utc>>,
    turn: u32,
    now: DateTime<Utc>,
) -> Result<Vec<Made>, ApiError> {
    let unchanged: HashSet<String> = kept.iter().map(|mix| mix.id.clone()).collect();
    let started = Instant::now();
    let mut tx = snapshot(pool).await?;
    let made = build(&mut tx, user, &libraries, kept, turn, now).await?;
    tx.commit().await?;
    tracing::info!(
        mixes = made.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "made the account's mixes"
    );
    // An empty set is not kept, so a first scan shows up at once.
    let until = made
        .iter()
        .map(|mix| mix.expires_at)
        .min()
        .unwrap_or(now)
        .min(ends(now).0);
    let ids: Vec<String> = made.iter().map(|mix| mix.id.clone()).collect();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM lists WHERE origin='mix' AND account_id=$1
         AND kind<>'blend' AND mix_key NOT IN (SELECT unnest($2::text[]))",
    )
    .bind(user)
    .bind([ids, lists::ranked_ids()].concat())
    .execute(&mut *tx)
    .await?;
    for (place, mix) in (0..).zip(&made) {
        // A weekly mix that stays keeps its date and its revision.
        if unchanged.contains(&mix.id) && made_at.contains_key(&mix.id) {
            sqlx::query(
                "UPDATE lists SET renew_at=$3,turn=$4,libraries=$5,place=$6
                 WHERE origin='mix' AND account_id=$1 AND mix_key=$2",
            )
            .bind(user)
            .bind(&mix.id)
            .bind(until)
            .bind(turn as i32)
            .bind(&libraries)
            .bind(place)
            .execute(&mut *tx)
            .await?;
            continue;
        }
        let kind =
            serde_json::to_value(mix.kind).map_err(|error| sqlx::Error::Encode(error.into()))?;
        let list = lists::List {
            mix: mix.id.clone(),
            kind: kind.as_str().unwrap_or_default().to_string(),
            title: mix.title.clone(),
            description: mix.description.clone(),
            about: mix.about.clone(),
            personal: mix.personal,
            made_at: now,
            expires_at: mix.expires_at,
            renew_at: until,
            revision: 1,
            turn: turn as i32,
            libraries: libraries.clone(),
            songs: mix.songs.clone(),
        };
        let mut why = mix.why.clone();
        why.resize(list.songs.len(), None);
        lists::save(&mut tx, user, &list, &why, place).await?;
    }
    tx.commit().await?;
    Ok(made)
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    album: Uuid,
    artist: Uuid,
    artist_name: String,
    year: Option<i32>,
    added_days: f32,
    plays: i32,
    /// Days since it was last played.
    age: Option<f32>,
    loved: bool,
    liked: bool,
    /// Its album or artist has a thumbs up.
    backed: bool,
    /// Its plays say nothing about what the account likes.
    unlearned: bool,
}

impl Row {
    fn heard(&self) -> bool {
        self.age.is_some() || self.loved || self.liked
    }

    fn reason(&self, now: DateTime<Utc>) -> Option<Reason> {
        Heard {
            loved: self.loved,
            liked: self.liked,
            backed: self.backed,
            plays: self.plays,
            age: self.age,
        }
        .reason(now)
    }

    /// How much this account cares for the song.
    fn affinity(&self) -> f64 {
        let backed = f64::from(self.backed);
        if !self.heard() {
            return backed;
        }
        let said = f64::from(self.loved) * 3.0 + f64::from(self.liked) * 2.0 + backed;
        if self.unlearned {
            return said;
        }
        let recent = self.age.map_or(0.0, |days| 1.0 / (1.0 + days / 30.0));
        f64::from(self.plays.max(0)).ln_1p() * 1.5 + f64::from(recent) + said
    }
}

/// Every song the account can play, with what is known about it.
struct Library {
    rows: Vec<Row>,
    at: HashMap<Uuid, usize>,
    /// Genre keys per row.
    genres: Vec<Vec<u32>>,
    /// The spelling shown for each genre key.
    names: Vec<String>,
    /// Scores of [`MOODS`] for analyzed songs.
    moods: HashMap<usize, [f32; MOODS.len()]>,
    styles: HashMap<usize, String>,
}

/// Classifier tag, mix title and the word that describes the songs.
const MOODS: [(&str, &str, &str); 6] = [
    ("mood_relaxed", "Wind down", "relaxed"),
    ("mood_party", "Party starters", "made for a party"),
    ("mood_aggressive", "High voltage", "intense"),
    ("mood_sad", "Blue hour", "melancholy"),
    ("mood_happy", "Good mood", "upbeat"),
    ("mood_acoustic", "Unplugged", "acoustic"),
];
const MOOD_SCORE: f32 = 0.55;

/// Spellings of one genre share a key.
fn genre_key(name: &str) -> String {
    name.to_lowercase()
        .replace('&', " and ")
        .replace([' ', '-', '_', '.', '\''], " ")
        .split_whitespace()
        .map(|word| if word == "n" { "and" } else { word })
        .collect::<Vec<_>>()
        .join(" ")
}

async fn load(
    conn: &mut PgConnection,
    user: Uuid,
    libraries: &[Uuid],
) -> Result<Library, ApiError> {
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "WITH nobody AS MATERIALIZED (
             SELECT r.id FROM entities r WHERE r.library_id = ANY($2) AND r.kind = 'artist' AND ",
        nobody!("r", "NULL::text"),
        "
         ), reaction AS MATERIALIZED (
             SELECT li.entity_id AS id, bool_or(l.type = 'loved') AS loved,
                    bool_or(l.type = 'liked') AS liked, bool_or(l.type = 'disliked') AS disliked
             FROM lists l JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id = l.id
             WHERE l.account_id = $1 AND l.type IN ('loved', 'liked', 'disliked')
             GROUP BY li.entity_id
         )
         SELECT i.id, a.id AS album,
                -- The songs of a compilation belong to who performs them, and
                -- else to nobody.
                CASE WHEN va.id IS NULL THEN r.id ELSE coalesce(own.id, i.id) END AS artist,
                CASE WHEN va.id IS NULL THEN r.display_title
                     ELSE coalesce(own.name, r.display_title) END AS artist_name,
                coalesce(i.year, a.year)::int4 AS year,
                (extract(epoch FROM now() - a.added_at) / 86400)::real AS added_days,
                coalesce(p.play_count, 0)::int4 AS plays,
                CASE WHEN p.last_played_at IS NOT NULL THEN
                    (extract(epoch FROM greatest(now() - p.last_played_at, interval '0')) / 86400)::real
                END AS age,
                coalesce(x.loved, false) AS loved, coalesce(x.liked, false) AS liked,
                i.id IN ",
        marked!("liked"),
        " AS backed,
                i.id IN (SELECT entity_id FROM unlearned_songs WHERE account_id = $1) AS unlearned
         FROM entities i
         JOIN entities a ON a.id = i.parent_id AND a.available AND a.kind = 'album'
         JOIN entities r ON r.id = a.parent_id AND r.available AND r.kind = 'artist'
         LEFT JOIN nobody va ON va.id = r.id
         LEFT JOIN LATERAL (
             SELECT e.id, e.display_title AS name FROM (
                 SELECT 1 AS source, n, artist_id FROM credit_entries
                 WHERE entry_type='person' AND entity_id = i.id AND role = 'performer'
                 UNION ALL
                 SELECT 2, position, artist_id FROM item_credits
                 WHERE credit_type='artist' AND entity_id = i.id AND role = 'performer'
             ) c
             JOIN entities e ON e.id = c.artist_id AND e.kind = 'artist'
             WHERE va.id IS NOT NULL AND e.id NOT IN (SELECT id FROM nobody)
             ORDER BY c.source, c.n, e.id LIMIT 1
         ) own ON true
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id = $1 AND p.entity_id = i.id
             AND p.position_unit = 'ms'
         LEFT JOIN reaction x ON x.id = i.id
         WHERE i.library_id = ANY($2) AND i.kind = 'track' AND i.available
           AND NOT coalesce(x.disliked, false)
           AND i.id NOT IN ",
        marked!("disliked"),
        "
         ORDER BY i.id"
    ))
    .bind(user)
    .bind(libraries)
    .fetch_all(&mut *conn)
    .await?;
    let at: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(n, row)| (row.id, n))
        .collect();

    let tagged: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT d.entity_id, d.value FROM entity_fields d
         JOIN entities e ON e.id = d.entity_id
         WHERE d.field_type='detail' AND d.key = 'genre' AND e.library_id = ANY($1)
           AND e.kind IN ('track', 'album', 'artist')
         ORDER BY d.entity_id, d.ordinal",
    )
    .bind(libraries)
    .fetch_all(&mut *conn)
    .await?;
    let mut keys = HashMap::<String, u32>::new();
    let mut spellings = Vec::<HashMap<String, u32>>::new();
    let mut of = HashMap::<Uuid, Vec<u32>>::new();
    for (id, name) in tagged {
        let key = genre_key(&name);
        if key.is_empty() {
            continue;
        }
        let next = keys.len() as u32;
        let key = *keys.entry(key).or_insert(next);
        if key == next {
            spellings.push(HashMap::new());
        }
        *spellings[key as usize].entry(name).or_default() += 1;
        let list = of.entry(id).or_default();
        if !list.contains(&key) {
            list.push(key);
        }
    }
    let names = spellings
        .into_iter()
        .map(|seen| {
            seen.into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(name, _)| name)
                .unwrap_or_default()
        })
        .collect();
    // A song's own genres count first, then its album's, then its artist's.
    // An artist's long list would put every song in most genres.
    let genres = rows
        .iter()
        .map(|row| {
            [row.id, row.album, row.artist]
                .iter()
                .find_map(|id| of.get(id))
                .map(|list| list.iter().take(3).copied().collect())
                .unwrap_or_default()
        })
        .collect();

    #[expect(
        clippy::type_complexity,
        reason = "The tuple follows the four columns of this query."
    )]
    let analyzed: Vec<(Uuid, Vec<String>, Vec<f32>, Option<String>)> = sqlx::query_as(
        "SELECT s.entity_id, p.tags, p.tag_scores, p.styles[1]
         FROM sonic_analysis p JOIN entity_files s ON s.file_id = p.file_id
         WHERE cardinality(p.tags) > 0",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut moods = HashMap::new();
    let mut styles = HashMap::new();
    for (id, tags, scores, style) in analyzed {
        let Some(&n) = at.get(&id) else { continue };
        let mut values = [0.0; MOODS.len()];
        for (tag, score) in tags.iter().zip(scores) {
            if let Some(mood) = MOODS.iter().position(|mood| mood.0 == tag) {
                values[mood] = score;
            }
        }
        moods.insert(n, values);
        if let Some(style) = style {
            styles.insert(n, style);
        }
    }
    Ok(Library {
        rows,
        at,
        genres,
        names,
        moods,
        styles,
    })
}

/// A number from 0 to 1 that depends only on its inputs.
fn roll(seed: &str, id: Uuid) -> f64 {
    let hash = Sha256::new()
        .chain_update(seed.as_bytes())
        .chain_update(id.as_bytes())
        .finalize();
    let mut head = [0; 8];
    head.copy_from_slice(&hash[..8]);
    (u64::from_be_bytes(head) >> 11) as f64 / (1u64 << 53) as f64
}

/// A mix before its songs are checked: the candidates in order of preference.
struct Draft {
    id: String,
    kind: MixKind,
    title: String,
    description: String,
    /// What stands in the title and the description, and whether the account's
    /// plays are the reason. See `said`.
    about: Option<Vec<String>>,
    personal: Option<bool>,
    pool: Vec<usize>,
    /// Why a song is among them, where the mix as a whole does not say it.
    why: HashMap<usize, Reason>,
    /// Songs one artist may hold.
    per_artist: usize,
    min_artists: usize,
}

impl Draft {
    fn new(id: String, kind: MixKind, title: String, description: String) -> Self {
        Self {
            id,
            kind,
            title,
            description,
            about: None,
            personal: None,
            pool: Vec::new(),
            why: HashMap::new(),
            per_artist: PER_ARTIST,
            min_artists: MIN_ARTISTS,
        }
    }

    fn about(mut self, personal: bool, about: Vec<String>) -> Self {
        self.about = Some(about);
        self.personal = Some(personal);
        self
    }

    /// Why this song is in the mix: what the account did with it, or else
    /// what the mix is about.
    fn reason(&self, n: usize, row: &Row, now: DateTime<Utc>) -> Option<Reason> {
        let about = || self.about.as_ref()?.first().cloned();
        row.reason(now)
            .or_else(|| self.why.get(&n).cloned())
            .or_else(|| {
                Some(match self.kind {
                    MixKind::Genre => Reason::one("song_genre", about()?),
                    MixKind::Mood => Reason::one("song_mood", about()?),
                    MixKind::Decade => Reason::one("song_decade", about()?),
                    MixKind::Sound => Reason::one("song_style", about()?),
                    MixKind::Unplayed => Reason::one("song_missed", row.artist_name.clone()),
                    MixKind::Fresh => Reason::plain("song_just_added"),
                    _ => return None,
                })
            })
    }
}

struct Maker<'a> {
    library: &'a Library,
    user: Uuid,
    day: String,
    week: String,
}

impl Maker<'_> {
    fn seed(&self, kind: MixKind, id: &str) -> String {
        let period = if kind.weekly() { &self.week } else { &self.day };
        format!("{}:{id}:{period}", self.user)
    }

    /// Weighted draw without replacement: favorites come more often, and a
    /// song heard today comes less often.
    fn draw(&self, seed: &str, songs: impl Iterator<Item = (usize, f64)>) -> Vec<usize> {
        let mut drawn: Vec<_> = songs
            .map(|(n, weight)| {
                let row = &self.library.rows[n];
                let fresh = if row.age.is_some_and(|days| days < 1.0) {
                    0.3
                } else {
                    1.0
                };
                let weight = (weight * fresh * (1.0 + row.affinity())).max(1e-6);
                (-roll(seed, row.id).max(1e-12).ln() / weight, n)
            })
            .collect();
        drawn.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        drawn.into_iter().map(|(_, n)| n).collect()
    }

    fn pool(&self, drawn: Vec<usize>, per_artist: usize) -> Vec<usize> {
        let mut held = HashMap::<Uuid, usize>::new();
        drawn
            .into_iter()
            .filter(|&n| {
                let count = held.entry(self.library.rows[n].artist).or_default();
                *count += 1;
                *count <= per_artist + 2
            })
            .take(POOL)
            .collect()
    }

    fn of(&self, mut draft: Draft, songs: impl Iterator<Item = (usize, f64)>) -> Draft {
        let seed = self.seed(draft.kind, &draft.id);
        draft.pool = self.pool(self.draw(&seed, songs), draft.per_artist);
        draft
    }

    /// Enough songs by enough artists to be worth making, counting only what
    /// the artist limit lets in.
    fn worthwhile(&self, songs: &[usize]) -> bool {
        let mut artists = HashMap::<Uuid, usize>::new();
        for &n in songs {
            *artists.entry(self.library.rows[n].artist).or_default() += 1;
        }
        let room: usize = artists.values().map(|&count| count.min(PER_ARTIST)).sum();
        // A few more than the minimum, for duplicates and files that are gone.
        artists.len() >= MIN_ARTISTS && room >= MIN_SONGS + 3
    }

    /// Whether a group holds a real share of what the account plays. One
    /// liked song does not make "you play a lot of" true.
    fn often(&self, affinity: f64) -> bool {
        let total: f64 = self.library.rows.iter().map(Row::affinity).sum();
        affinity >= (total * 0.1).max(6.0)
    }

    /// Groups of songs, the ones the account cares for most first. The two
    /// favorites stay, and the rest of the places rotate among the next ones.
    fn pick<K: Clone + Ord>(
        &self,
        groups: &BTreeMap<K, Vec<usize>>,
        seed: &str,
        fixed: usize,
        places: usize,
    ) -> Vec<(K, f64)> {
        let mut ranked: Vec<_> = groups
            .iter()
            .filter(|(_, songs)| self.worthwhile(songs))
            .map(|(key, songs)| {
                let affinity: f64 = songs.iter().map(|&n| self.library.rows[n].affinity()).sum();
                (key.clone(), affinity, songs.len())
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then(b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(places * 3);
        let mut chosen: Vec<_> = ranked.drain(..fixed.min(ranked.len())).collect();
        ranked.sort_by_cached_key(|(key, ..)| {
            let at = groups.keys().position(|k| k == key).unwrap_or_default();
            (roll(seed, Uuid::from_u128(at as u128)) * 1e12) as u64
        });
        chosen.extend(ranked);
        chosen
            .into_iter()
            .map(|(key, affinity, _)| (key, affinity))
            .collect()
    }

    fn genres(&self) -> Vec<Draft> {
        let mut groups = BTreeMap::<u32, Vec<usize>>::new();
        for (n, genres) in self.library.genres.iter().enumerate() {
            for &genre in genres {
                groups.entry(genre).or_default().push(n);
            }
        }
        let mut drafts = Vec::<Draft>::new();
        let seed = format!("{}:genre:{}", self.user, self.day);
        for (genre, affinity) in self.pick(&groups, &seed, 2, 4) {
            if drafts.len() == 4 {
                break;
            }
            let name = &self.library.names[genre as usize];
            let spoken = name.to_lowercase();
            let slug = genre_key(name).replace(' ', "-");
            let draft = Draft::new(
                format!("genre-{slug}"),
                MixKind::Genre,
                format!("{} mix", capitalized(name)),
                if self.often(affinity) {
                    format!("Because you play a lot of {spoken}")
                } else {
                    format!("There is plenty of {spoken} in your library")
                },
            )
            .about(self.often(affinity), vec![name.clone()]);
            let draft = self.of(draft, groups[&genre].iter().map(|&n| (n, 1.0)));
            // Two names for nearly the same songs make one mix.
            let songs: HashSet<usize> = draft.pool.iter().take(SIZE).copied().collect();
            if drafts.iter().any(|other| {
                let shared = other.pool.iter().take(SIZE);
                shared.filter(|n| songs.contains(n)).count() * 2 > songs.len()
            }) {
                continue;
            }
            drafts.push(draft);
        }
        drafts
    }

    fn moods(&self) -> Vec<Draft> {
        let mut groups = BTreeMap::<usize, Vec<usize>>::new();
        for (&n, scores) in &self.library.moods {
            for (mood, &score) in scores.iter().enumerate() {
                if score >= MOOD_SCORE {
                    groups.entry(mood).or_default().push(n);
                }
            }
        }
        for songs in groups.values_mut() {
            songs.sort_unstable();
        }
        let mut drafts = Vec::new();
        let seed = format!("{}:mood:{}", self.user, self.day);
        for (mood, affinity) in self.pick(&groups, &seed, 1, 2).into_iter().take(2) {
            let (tag, title, word) = MOODS[mood];
            let draft = Draft::new(
                format!("mood-{}", tag.trim_start_matches("mood_")),
                MixKind::Mood,
                title.to_owned(),
                if self.often(affinity) {
                    format!("Because much of what you play sounds {word}")
                } else {
                    format!("Songs that sound {word}")
                },
            )
            .about(
                self.often(affinity),
                vec![tag.trim_start_matches("mood_").to_owned()],
            );
            let songs = groups[&mood].iter().map(|&n| {
                let score = f64::from(self.library.moods[&n][mood]);
                (n, score.powi(4))
            });
            drafts.push(self.of(draft, songs));
        }
        drafts
    }

    fn decades(&self) -> Vec<Draft> {
        let mut groups = BTreeMap::<i32, Vec<usize>>::new();
        for (n, row) in self.library.rows.iter().enumerate() {
            if let Some(year) = row.year.filter(|year| (1900..2100).contains(year)) {
                groups.entry(year / 10 * 10).or_default().push(n);
            }
        }
        let seed = format!("{}:decade:{}", self.user, self.week);
        self.pick(&groups, &seed, 1, 2)
            .into_iter()
            .take(2)
            .map(|(decade, affinity)| {
                let short = if (1910..2000).contains(&decade) {
                    format!("{}s", decade % 100)
                } else {
                    format!("{decade}s")
                };
                let draft = Draft::new(
                    format!("decade-{decade}"),
                    MixKind::Decade,
                    format!("{short} mix"),
                    if self.often(affinity) {
                        format!("Because you play a lot from the {decade}s")
                    } else {
                        format!("Music from the {decade}s in your library")
                    },
                )
                .about(self.often(affinity), vec![decade.to_string()]);
                self.of(draft, groups[&decade].iter().map(|&n| (n, 1.0)))
            })
            .collect()
    }

    /// Songs the account has not played by artists it does.
    fn unplayed(&self) -> Option<Draft> {
        let mut artists = HashMap::<Uuid, f64>::new();
        for row in &self.library.rows {
            if row.affinity() > 0.0 {
                *artists.entry(row.artist).or_default() += row.affinity();
            }
        }
        let draft = Draft::new(
            "unplayed".to_owned(),
            MixKind::Unplayed,
            "Not played yet".to_owned(),
            "Songs you have missed by artists you play".to_owned(),
        );
        // Often only a few played artists have songs left.
        let draft = Draft {
            per_artist: 8,
            ..draft
        };
        let songs = self.library.rows.iter().enumerate().filter_map(|(n, row)| {
            let weight = artists.get(&row.artist)?;
            (!row.heard()).then_some((n, weight.ln_1p() + 0.1))
        });
        (!artists.is_empty()).then(|| self.of(draft, songs))
    }

    /// Recent additions, once they are a small part of the library.
    fn fresh(&self) -> Option<Draft> {
        let songs: Vec<usize> = (0..self.library.rows.len())
            .filter(|&n| self.library.rows[n].added_days <= 30.0)
            .collect();
        if songs.len() * 2 > self.library.rows.len() {
            return None;
        }
        let draft = Draft::new(
            "fresh".to_owned(),
            MixKind::Fresh,
            "Just added".to_owned(),
            "New to your library this month".to_owned(),
        );
        Some(self.of(draft, songs.into_iter().map(|n| (n, 1.0))))
    }

    /// The fallback for a library with little to group it by.
    fn surprise(&self) -> Draft {
        let draft = Draft::new(
            "surprise".to_owned(),
            MixKind::Surprise,
            "A bit of everything".to_owned(),
            "A new pick from all of your library".to_owned(),
        );
        // The pool bounds the draw, not the number of songs looked at.
        self.of(draft, (0..self.library.rows.len()).map(|n| (n, 1.0)))
    }

    /// Favorite artists, or large ones, rotating by week.
    fn artists(&self) -> Vec<(Uuid, bool)> {
        let mut groups = BTreeMap::<Uuid, (f64, usize)>::new();
        for row in &self.library.rows {
            let group = groups.entry(row.artist).or_default();
            group.0 += row.affinity();
            group.1 += 1;
        }
        let mut ranked: Vec<_> = groups
            .into_iter()
            .filter(|(artist, (_, songs))| {
                *songs >= 5 && {
                    let name = self.name(*artist).to_lowercase();
                    !["various artists", "unknown artist"].contains(&name.as_str())
                }
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.1.0
                .total_cmp(&a.1.0)
                .then(b.1.1.cmp(&a.1.1))
                .then(a.0.cmp(&b.0))
        });
        let played = ranked
            .iter()
            .filter(|(_, (affinity, _))| *affinity >= 3.0)
            .count();
        ranked.truncate(if played >= 2 { played.min(8) } else { 8 });
        let seed = format!("{}:artist:{}", self.user, self.week);
        ranked.sort_by_cached_key(|(artist, _)| (roll(&seed, *artist) * 1e12) as u64);
        ranked
            .into_iter()
            .map(|(artist, (affinity, _))| (artist, affinity >= 3.0))
            .collect()
    }

    fn name(&self, artist: Uuid) -> &str {
        self.library
            .rows
            .iter()
            .find(|row| row.artist == artist)
            .map_or("", |row| row.artist_name.as_str())
    }

    /// The artist, with songs that sound close or share a genre around them.
    fn artist(&self, artist: Uuid, played: bool, near: &[(Uuid, f32)]) -> Draft {
        let name = self.name(artist).to_owned();
        let mut draft = Draft::new(
            format!("artist-{artist}"),
            MixKind::Artist,
            format!("{name} and more"),
            if played {
                format!("Because you play {name} a lot")
            } else {
                format!("Built around {name} from your library")
            },
        )
        .about(played, vec![name.clone()]);
        let seed = self.seed(draft.kind, &draft.id);
        let own: Vec<usize> = (0..self.library.rows.len())
            .filter(|&n| self.library.rows[n].artist == artist)
            .collect();
        let genres: HashSet<u32> = own
            .iter()
            .flat_map(|&n| self.library.genres[n].iter().copied())
            .collect();
        let mut others: HashMap<usize, f64> = near
            .iter()
            .filter_map(|(id, score)| {
                let &n = self.library.at.get(id)?;
                Some((n, f64::from(*score).powi(8) * 40.0))
            })
            .collect();
        for (n, tags) in self.library.genres.iter().enumerate() {
            let shared = tags.iter().filter(|genre| genres.contains(genre)).count();
            if shared > 0 {
                *others.entry(n).or_default() += shared as f64 / genres.len() as f64;
            }
        }
        others.retain(|&n, _| self.library.rows[n].artist != artist);
        for &n in &own {
            draft
                .why
                .insert(n, Reason::one("song_by_artist", name.clone()));
        }
        let near: HashSet<usize> = near
            .iter()
            .filter_map(|(id, _)| self.library.at.get(id).copied())
            .collect();
        for &n in others.keys() {
            let shared = self.library.genres[n]
                .iter()
                .find(|genre| genres.contains(genre));
            let reason = match shared {
                _ if near.contains(&n) => Reason::one("song_like_artist", name.clone()),
                Some(genre) => {
                    Reason::one("song_genre", self.library.names[*genre as usize].clone())
                }
                None => continue,
            };
            draft.why.insert(n, reason);
        }
        let mut others: Vec<_> = others.into_iter().collect();
        others.sort_unstable_by_key(|(n, _)| *n);
        let mine = self.draw(&seed, own.into_iter().map(|n| (n, 1.0)));
        let theirs = self.pool(self.draw(&seed, others.into_iter()), 3);
        // Two songs by others for each of the artist's, up to a third.
        let mut mine = mine.into_iter().take(SIZE / 3);
        for pair in theirs.chunks(2) {
            draft.pool.extend(mine.next());
            draft.pool.extend_from_slice(pair);
            if draft.pool.len() >= POOL {
                break;
            }
        }
        draft.per_artist = SIZE / 3;
        draft
    }
}

pub(super) fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

/// Spherical k-means with a start that depends only on the vectors.
fn cluster(vectors: &[Vec<f32>], k: usize) -> Vec<Vec<usize>> {
    let mut centers = vec![vectors[0].clone()];
    while centers.len() < k {
        let far = (0..vectors.len())
            .min_by(|&a, &b| {
                let near = |n: usize| {
                    centers
                        .iter()
                        .map(|center| search::cosine(center, &vectors[n]))
                        .fold(f32::MIN, f32::max)
                };
                near(a).total_cmp(&near(b))
            })
            .unwrap_or_default();
        centers.push(vectors[far].clone());
    }
    let mut groups = vec![Vec::new(); k];
    for _ in 0..12 {
        let mut next = vec![Vec::new(); k];
        for (n, vector) in vectors.iter().enumerate() {
            let best = (0..k)
                .max_by(|&a, &b| {
                    search::cosine(&centers[a], vector)
                        .total_cmp(&search::cosine(&centers[b], vector))
                })
                .unwrap_or_default();
            next[best].push(n);
        }
        if next == groups {
            break;
        }
        groups = next;
        for (center, members) in centers.iter_mut().zip(&groups) {
            if let Some(mean) = search::center(members.iter().map(|&n| (vectors[n].clone(), 1.0))) {
                *center = mean;
            }
        }
    }
    groups
}

/// Up to three groups of songs that sound alike, from what the account plays,
/// or from a sample of the library while it has played little.
async fn sounds(
    conn: &mut PgConnection,
    user: Uuid,
    maker: &Maker<'_>,
) -> Result<Vec<Draft>, ApiError> {
    let library = maker.library;
    let mut heard: Vec<usize> = (0..library.rows.len())
        .filter(|&n| {
            let row = &library.rows[n];
            row.heard() && row.affinity() > 0.0 && library.moods.contains_key(&n)
        })
        .collect();
    heard.sort_by(|&a, &b| {
        library.rows[b]
            .affinity()
            .total_cmp(&library.rows[a].affinity())
            .then(a.cmp(&b))
    });
    heard.truncate(TASTE_SONGS);
    // Fewer songs than a mix needs would leave no sound mix at all.
    let personal = heard.len() >= MIN_SONGS;
    let sample = if personal {
        heard
    } else {
        let seed = format!("{}:sound:{}", maker.user, maker.week);
        let mut analyzed: Vec<usize> = library.moods.keys().copied().collect();
        analyzed.sort_by_cached_key(|&n| (roll(&seed, library.rows[n].id) * 1e15) as u64);
        analyzed.truncate(TASTE_SONGS);
        analyzed
    };
    if sample.len() < MIN_SONGS {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = sample.iter().map(|&n| library.rows[n].id).collect();
    let found: Vec<(Uuid, Vec<f32>)> = sqlx::query_as(
        "SELECT DISTINCT ON (s.entity_id) s.entity_id, p.embedding
         FROM entity_files s JOIN sonic_analysis p ON p.file_id = s.file_id
         WHERE s.entity_id = ANY($1) AND p.embedding IS NOT NULL
         ORDER BY s.entity_id, s.part_number, s.file_id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let (songs, vectors): (Vec<usize>, Vec<Vec<f32>>) = found
        .into_iter()
        .filter_map(|(id, vector)| Some((*library.at.get(&id)?, search::normalize(vector)?)))
        .unzip();
    if vectors.len() < MIN_SONGS {
        return Ok(Vec::new());
    }
    let k = (vectors.len() / 12).clamp(1, 3);
    let mut groups = cluster(&vectors, k);
    groups.sort_by_key(|group| std::cmp::Reverse(group.len()));
    let mut drafts = Vec::new();
    let mut centers = Vec::<Vec<f32>>::new();
    let mut named = HashSet::new();
    for members in groups {
        let Some(center) = search::center(members.iter().map(|&n| (vectors[n].clone(), 1.0)))
        else {
            continue;
        };
        if members.len() < 4
            || centers
                .iter()
                .any(|other| search::cosine(other, &center) > 0.92)
        {
            continue;
        }
        let mut styles = HashMap::<&str, usize>::new();
        let mut artists = HashMap::<Uuid, f64>::new();
        for &n in &members {
            let song = songs[n];
            if let Some(style) = library.styles.get(&song) {
                let style = style.rsplit("---").next().unwrap_or(style);
                *styles.entry(style).or_default() += 1;
            }
            *artists.entry(library.rows[song].artist).or_default() +=
                1.0 + library.rows[song].affinity();
        }
        let mut styles: Vec<_> = styles.into_iter().collect();
        styles.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let Some(style) = styles
            .into_iter()
            .map(|(style, _)| style)
            .find(|style| named.insert((*style).to_owned()))
        else {
            continue;
        };
        let mut artists: Vec<_> = artists.into_iter().collect();
        artists.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let names: Vec<_> = artists
            .iter()
            .take(2)
            .map(|(artist, _)| maker.name(*artist))
            .collect();
        let like = names.join(" and ");
        let draft = Draft::new(
            format!("sound-{}", drafts.len() + 1),
            MixKind::Sound,
            if personal {
                format!("Your {style} side")
            } else {
                format!("The {style} corner")
            },
            if personal {
                format!("Sounds like the {like} you play")
            } else {
                format!("Songs from your library that sound like {like}")
            },
        )
        .about(
            personal,
            std::iter::once(style.to_string())
                .chain(names.iter().map(|name| name.to_string()))
                .collect(),
        );
        let mut close = HashMap::<usize, f64>::new();
        for row in search::neighbors(conn, user, &center).await? {
            if let (Some(&n), Some(vector)) =
                (library.at.get(&row.id), search::normalize(row.embedding))
            {
                let score = f64::from(search::cosine(&center, &vector));
                if score >= f64::from(search::MIN_SIMILARITY) {
                    close.insert(n, score.powi(8));
                }
            }
        }
        for &n in &members {
            let score = f64::from(search::cosine(&center, &vectors[n]));
            close.insert(songs[n], score.max(0.0).powi(8));
        }
        let mut close: Vec<_> = close.into_iter().collect();
        close.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        close.truncate(SIZE * 2);
        drafts.push(maker.of(draft, close.into_iter()));
        centers.push(center);
    }
    Ok(drafts)
}

/// Order the songs so that one artist does not follow itself. An artist with
/// most of the remaining songs goes whenever it can, or it would be left over.
fn spread(mut songs: Vec<(Uuid, Uuid)>) -> Vec<Uuid> {
    let mut ordered = Vec::with_capacity(songs.len());
    let mut last = None;
    while !songs.is_empty() {
        let mut left = HashMap::<Uuid, usize>::new();
        for (_, artist) in &songs {
            *left.entry(*artist).or_default() += 1;
        }
        let crowded = left
            .into_iter()
            .find(|(artist, count)| *count * 2 > songs.len() && Some(*artist) != last)
            .map(|(artist, _)| artist);
        let Some(at) = songs.iter().position(|(_, artist)| {
            crowded.map_or(Some(*artist) != last, |crowded| crowded == *artist)
        }) else {
            break;
        };
        let (id, artist) = songs.remove(at);
        ordered.push(id);
        last = Some(artist);
    }
    ordered
}

async fn build(
    conn: &mut PgConnection,
    user: Uuid,
    libraries: &[Uuid],
    kept: Vec<Made>,
    turn: u32,
    now: DateTime<Utc>,
) -> Result<Vec<Made>, ApiError> {
    if libraries.is_empty() {
        return Ok(Vec::new());
    }
    let library = load(conn, user, libraries).await?;
    if library.rows.len() < MIN_SONGS {
        return Ok(Vec::new());
    }
    let week = now.iso_week();
    let turned = match turn {
        0 => String::new(),
        turn => format!("#{turn}"),
    };
    let maker = Maker {
        library: &library,
        user,
        day: format!("{}{turned}", now.date_naive()),
        week: format!("{}-{}{turned}", week.year(), week.week()),
    };
    let has = |kind| kept.iter().any(|mix| mix.kind == kind);
    let mut drafts = maker.genres();
    if !has(MixKind::Sound) {
        drafts.extend(sounds(conn, user, &maker).await?);
    }
    drafts.extend(maker.moods());
    if !has(MixKind::Artist) {
        let mut made = 0;
        for (artist, played) in maker.artists().into_iter().take(4) {
            if made == 2 {
                break;
            }
            let near = match search::seed(conn, user, artist).await {
                Ok(seed) => match search::seed_center(conn, &seed).await? {
                    Some(center) => search::neighbors(conn, user, &center)
                        .await?
                        .into_iter()
                        .filter_map(|row| {
                            let vector = search::normalize(row.embedding)?;
                            let score = search::cosine(&center, &vector);
                            (score >= search::MIN_SIMILARITY).then_some((row.id, score))
                        })
                        .collect(),
                    None => Vec::new(),
                },
                Err(_) => continue,
            };
            let draft = maker.artist(artist, played, &near);
            if draft.pool.len() >= MIN_SONGS {
                drafts.push(draft);
                made += 1;
            }
        }
    }
    drafts.extend(maker.unplayed());
    if !has(MixKind::Decade) {
        drafts.extend(maker.decades());
    }
    if !has(MixKind::Fresh) {
        drafts.extend(maker.fresh());
    }
    if drafts.len() + kept.len() < 3 {
        drafts.push(maker.surprise());
    }

    // One check of files, grants and recordings for all candidates.
    let ids: Vec<Uuid> = drafts
        .iter()
        .flat_map(|draft| draft.pool.iter().map(|&n| library.rows[n].id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let playable: HashMap<Uuid, mixes::Track> = mixes::tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|track| (track.id, track))
        .collect();
    let flow = Flow::of(conn, playable.values()).await?;
    let (day_end, week_end) = ends(now);
    let mut made: Vec<Made> = kept;
    for draft in drafts {
        let mut recordings = mixes::Recordings::default();
        let mut artists = HashMap::<Uuid, usize>::new();
        let mut albums = HashMap::<Uuid, usize>::new();
        let mut songs = Vec::new();
        let mut why = HashMap::new();
        for &n in &draft.pool {
            if songs.len() == flow::candidates(SIZE) {
                break;
            }
            let row = &library.rows[n];
            let Some(track) = playable.get(&row.id) else {
                continue;
            };
            let by_artist = artists.entry(track.artist).or_default();
            let on_album = albums.entry(row.album).or_default();
            if *by_artist >= draft.per_artist
                || (*on_album >= 4 && draft.kind != MixKind::Artist)
                || !recordings.reserve(track)
            {
                continue;
            }
            *by_artist += 1;
            *on_album += 1;
            songs.push((row.id, track.artist));
            why.insert(row.id, draft.reason(n, row, now));
        }
        let by: HashMap<Uuid, Uuid> = songs.iter().copied().collect();
        let songs = flow.choose(songs.into_iter().map(|(id, _)| id).collect(), SIZE);
        let songs = spread(songs.into_iter().map(|id| (id, by[&id])).collect());
        let artists: HashSet<Uuid> = songs.iter().map(|id| by[id]).collect();
        let enough = artists.len() >= draft.min_artists;
        let songs = flow.order(None, songs);
        if enough && songs.len() >= MIN_SONGS {
            made.push(Made {
                id: draft.id,
                kind: draft.kind,
                title: draft.title,
                description: draft.description,
                about: draft.about,
                personal: draft.personal,
                expires_at: if draft.kind.weekly() {
                    week_end
                } else {
                    day_end
                },
                why: songs.iter().map(|id| why.remove(id).flatten()).collect(),
                songs,
            });
        }
    }
    // A stable order by kind, the most personal first.
    made.sort_by_key(|mix| match mix.kind {
        MixKind::Sound => 0,
        MixKind::Genre => 1,
        MixKind::Artist => 2,
        MixKind::Mood => 3,
        MixKind::Decade => 4,
        MixKind::Unplayed => 5,
        MixKind::Fresh => 6,
        _ => 7,
    });
    Ok(made)
}

/// The songs in these mixes that the account can still play.
pub(super) async fn playable(
    conn: &mut PgConnection,
    user: Uuid,
    made: &[Made],
) -> Result<HashMap<Uuid, mixes::Track>, ApiError> {
    let ids: Vec<Uuid> = made
        .iter()
        .flat_map(|mix| mix.songs.iter().copied())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    Ok(mixes::tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|track| (track.id, track))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_genre_share_a_key() {
        assert_eq!(genre_key("Drum & Bass"), genre_key("drum-n-bass"));
    }

    #[test]
    fn an_artist_never_follows_itself() {
        let id = |n| Uuid::from_u128(n);
        let songs = vec![
            (id(1), id(9)),
            (id(2), id(8)),
            (id(3), id(7)),
            (id(4), id(7)),
        ];
        assert_eq!(spread(songs), [1, 3, 2, 4].map(id));
    }

    #[test]
    fn a_week_ends_on_monday() {
        let now = "2026-12-22T15:00:00Z".parse().unwrap();
        let (day, week) = ends(now);
        assert_eq!(day.to_rfc3339(), "2026-12-23T00:00:00+00:00");
        assert_eq!(week.to_rfc3339(), "2026-12-28T00:00:00+00:00");
    }
}

#[cfg(test)]
#[test]
fn a_mix_says_what_it_is_about() {
    let about = |values: &[&str]| -> Vec<String> { values.iter().map(|v| v.to_string()).collect() };
    let said = |kind, values: &[&str], personal| {
        let (title, description) = said(kind, Some(&about(values)), Some(personal));
        serde_json::json!([title, description])
    };
    assert_eq!(
        said(MixKind::Decade, &["1990"], true),
        serde_json::json!([
            {"code": "decade_mix", "values": {"decade": 1990}},
            {"code": "decade_you_play", "values": {"decade": 1990}}
        ])
    );
    assert_eq!(
        said(MixKind::Mood, &["sad"], false),
        serde_json::json!([null, {"code": "mood_in_library", "values": {"mood": "sad"}}])
    );
    assert_eq!(
        said(MixKind::Sound, &["Trance", "Armin"], false),
        serde_json::json!([
            {"code": "style_corner", "values": {"style": "Trance"}},
            {"code": "sounds_like", "values": {"artist": "Armin"}}
        ])
    );
    assert_eq!(
        said(MixKind::Sound, &["Trance", "Armin", "Tiesto"], true)[1],
        serde_json::json!({
            "code": "sounds_like_you_play",
            "values": {"artist": "Armin", "second_artist": "Tiesto"}
        })
    );
    assert_eq!(
        said(MixKind::Fresh, &[], true),
        serde_json::json!([null, null])
    );
    assert_eq!(super::made::said(MixKind::Genre, None, None), (None, None));
}
