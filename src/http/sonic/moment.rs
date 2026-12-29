//! The mix for this time of the day: the genre that an account comes back to in
//! the morning, the afternoon, the evening or the night. Without such a habit
//! there is none, and the client shows no guess.

use std::collections::HashSet;

use chrono::{DateTime, NaiveTime, Timelike, Utc};
use sqlx::{PgConnection, PgPool};

use super::{
    draw, lists,
    made::{self, Made, MixKind},
    mixes,
    reasons::Reason,
    stations::genre_tracks,
    *,
};

pub(super) const ID: &str = "moment";
/// Different days on which a genre was played at this time, of the last 90.
const DAYS: i64 = 4;
const SIZE: usize = 50;
const MIN_SONGS: usize = 15;
const POOL: i64 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Night,
    Morning,
    Afternoon,
    Evening,
}

impl Part {
    fn of(hour: u32) -> Self {
        match hour {
            0..5 => Self::Night,
            5..12 => Self::Morning,
            12..17 => Self::Afternoon,
            _ => Self::Evening,
        }
    }

    /// The hours from the first to the one that no longer belongs to it.
    fn hours(self) -> (u32, u32) {
        match self {
            Self::Night => (0, 5),
            Self::Morning => (5, 12),
            Self::Afternoon => (12, 17),
            Self::Evening => (17, 24),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Night => "night",
            Self::Morning => "morning",
            Self::Afternoon => "afternoon",
            Self::Evening => "evening",
        }
    }

    fn title(self, genre: &str) -> String {
        match self {
            Self::Night => format!("{genre} tonight"),
            Self::Morning => format!("{genre} this morning"),
            Self::Afternoon => format!("{genre} this afternoon"),
            Self::Evening => format!("{genre} this evening"),
        }
    }
}

/// The part of the day on a clock that is `offset` minutes ahead of UTC, and
/// when it ends.
fn part_at(now: DateTime<Utc>, offset: i32) -> (Part, DateTime<Utc>) {
    let ahead = chrono::Duration::minutes(offset.into());
    let local = (now + ahead).naive_utc();
    let part = Part::of(local.hour());
    let midnight = local.date().and_time(NaiveTime::MIN);
    let end = midnight + chrono::Duration::hours(part.hours().1.into());
    (part, end.and_utc() - ahead)
}

#[derive(sqlx::FromRow)]
struct Habit {
    genre: String,
    /// Plays at this time and in all, and the days of the first.
    here: i64,
    plays: i64,
    days: i64,
    songs: Vec<Uuid>,
}

/// The genre that says most about this time: one that comes back on many days,
/// and more so than at other times.
fn strongest(habits: Vec<Habit>) -> Option<Habit> {
    let here: i64 = habits.iter().map(|habit| habit.here).sum();
    let plays: i64 = habits.iter().map(|habit| habit.plays).sum();
    let score = |habit: &Habit| {
        let usual = habit.plays as f64 / plays.max(1) as f64;
        let now = habit.here as f64 / here.max(1) as f64;
        habit.days as f64 * (now / usual.max(1e-9)).clamp(0.5, 3.0)
    };
    habits
        .into_iter()
        .filter(|habit| habit.days >= DAYS)
        .max_by(|a, b| {
            score(a)
                .total_cmp(&score(b))
                .then(a.here.cmp(&b.here))
                .then(b.genre.cmp(&a.genre))
        })
}

async fn habits(
    conn: &mut PgConnection,
    user: Uuid,
    libraries: &[Uuid],
    part: Part,
    offset: i32,
) -> Result<Vec<Habit>, ApiError> {
    let (from, to) = part.hours();
    Ok(sqlx::query_as(
        "WITH plays AS MATERIALIZED (
             SELECT p.entity_id, l.at::date AS day,
                    extract(hour FROM l.at) >= $3 AND extract(hour FROM l.at) < $4 AS here
             FROM play_events p
             CROSS JOIN LATERAL (
                 SELECT p.started_at AT TIME ZONE 'UTC' + $2 * interval '1 minute' AS at
             ) l
             JOIN entities e ON e.id = p.entity_id AND e.available AND e.library_id = ANY($5)
             WHERE p.account_id = $1 AND p.kind = 'track' AND p.completed
               AND p.started_at > now() - interval '90 days'
               AND p.entity_id NOT IN (
                   SELECT entity_id FROM unlearned_songs WHERE account_id = $1)
         )
         SELECT g.value AS genre, count(*) FILTER (WHERE here) AS here, count(*) AS plays,
                count(DISTINCT day) FILTER (WHERE here) AS days,
                coalesce(array_agg(DISTINCT entity_id) FILTER (WHERE here), '{}') AS songs
         FROM plays CROSS JOIN LATERAL (
             SELECT value FROM entity_fields d
             WHERE d.field_type='detail' AND d.entity_id = plays.entity_id AND d.key = 'genre'
               AND octet_length(value) <= 200
             ORDER BY ordinal LIMIT 3
         ) g GROUP BY g.value",
    )
    .bind(user)
    .bind(offset)
    .bind(from as i32)
    .bind(to as i32)
    .bind(libraries)
    .fetch_all(conn)
    .await?)
}

/// The mix of this time, drawn when the last one has ended.
pub(super) async fn current(
    pool: &PgPool,
    user: Uuid,
    offset: i32,
) -> Result<Option<Made>, ApiError> {
    let libraries = made::granted(pool, user).await?;
    let now = Utc::now();
    let (part, ends) = part_at(now, offset);
    let mut conn = pool.acquire().await?;
    let kept = lists::one(&mut conn, user, ID).await?.filter(|list| {
        list.renew_at > now
            && list.libraries == libraries
            && list
                .about
                .as_ref()
                .and_then(|about| about.first())
                .map(String::as_str)
                == Some(part.name())
    });
    drop(conn);
    if let Some(list) = kept {
        return Ok(Made::kept(list));
    }
    let mut read = snapshot(pool).await?;
    let habits = habits(&mut read, user, &libraries, part, offset).await?;
    let Some(habit) = strongest(habits) else {
        return Ok(None);
    };
    let order = draw::chance();
    let often: HashSet<Uuid> = habit.songs.into_iter().collect();
    let mut ids = genre_tracks(&mut read, user, &habit.genre, POOL, order).await?;
    ids.extend(&often);
    ids.sort_unstable();
    ids.dedup();
    let songs = mixes::tracks(&mut read, user, &ids).await?;
    let mut why: std::collections::HashMap<Uuid, Reason> = songs
        .iter()
        .map(|track| {
            let reason = if often.contains(&track.id) {
                Reason::plain("song_this_time")
            } else {
                track
                    .heard()
                    .reason(now)
                    .unwrap_or_else(|| Reason::one("song_genre", habit.genre.clone()))
            };
            (track.id, reason)
        })
        .collect();
    let ranked = songs
        .into_iter()
        .map(|track| {
            let today = track.heard().age.is_some_and(|days| days < 1.0);
            let score = draw::part(order, track.id)
                + track.feedback() * 0.25
                + f32::from(often.contains(&track.id)) * 0.4
                - f32::from(today) * 0.6;
            (track, score)
        })
        .collect();
    let blocked = mixes::blocked_recordings(&mut read, user, &[], false).await?;
    let songs = mixes::listed(&mut read, ranked, SIZE, blocked).await?;
    read.commit().await?;
    if songs.len() < MIN_SONGS {
        return Ok(None);
    }
    let why: Vec<_> = songs.iter().map(|id| why.remove(id)).collect();
    let genre = made::capitalized(&habit.genre);
    let list = lists::List {
        mix: ID.into(),
        kind: MixKind::Moment.name(),
        title: part.title(&genre),
        description: format!("Because you often play {} at this time", habit.genre),
        about: Some(vec![part.name().into(), genre]),
        personal: Some(true),
        made_at: now,
        expires_at: ends,
        renew_at: ends,
        revision: 1,
        turn: 0,
        libraries,
        songs,
    };
    let mut tx = pool.begin().await?;
    // A server from before this mix takes it for a made one: let it come last.
    lists::save(&mut tx, user, &list, &why, 1000).await?;
    tx.commit().await?;
    Ok(Made::kept(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_of_the_day_follows_the_clock_of_the_listener() {
        let at = |time: &str| time.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            part_at(at("2026-12-27T16:30:00Z"), 60),
            (Part::Evening, at("2026-12-27T23:00:00Z"))
        );
        assert_eq!(
            part_at(at("2026-12-27T16:30:00Z"), 0),
            (Part::Afternoon, at("2026-12-27T17:00:00Z"))
        );
        assert_eq!(
            part_at(at("2026-12-27T02:00:00Z"), -300),
            (Part::Evening, at("2026-12-27T05:00:00Z"))
        );
    }

    #[test]
    fn a_habit_needs_days_and_wins_by_its_time() {
        let habit = |genre: &str, here, plays, days| Habit {
            genre: genre.into(),
            here,
            plays,
            days,
            songs: Vec::new(),
        };
        // Pop is played at all times. Jazz comes back in the evening.
        let best = strongest(vec![
            habit("pop", 40, 200, 9),
            habit("jazz", 30, 35, 8),
            habit("noise", 90, 90, 1),
        ]);
        assert_eq!(best.unwrap().genre, "jazz");
        assert!(strongest(vec![habit("noise", 90, 90, 3)]).is_none());
    }
}
