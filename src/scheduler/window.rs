//! Work windows. Each kind of background work can have a daily window in the
//! server's local time. Outside it, a worker puts the job back to wait instead
//! of running it. Running jobs finish. A job that a person asked for never
//! waits.
//!
//! A window is a `config` row without an account: `window_<kind>`, with the
//! value `HH:MM-HH:MM`. Two keys in the metadata of a River job carry the rest.
//! `requested` marks work that a person waits for. `window` marks a job that
//! its window holds.

use std::time::Duration;

use chrono::{DateTime, Days, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

use crate::{
    Timestamp,
    jobs::settings::store,
    keys::{Key, Scope},
};

/// The kinds of work that take a window, and the queue that holds each.
pub(crate) const KINDS: [(&str, &str); 8] = [
    ("library_scans", "library"),
    ("maintenance", "maintenance"),
    ("music_analysis", "sonic"),
    ("skip_markers", "markers"),
    ("audio_preparation", "audio_preparation"),
    ("video_preparation", "video_preparation"),
    ("artwork", "artwork"),
    ("saving", "beside"),
];

const PREFIX: &str = "window_";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    /// Minutes after local midnight. The window includes this time.
    pub start: u16,
    /// Minutes after local midnight. The window excludes this time. An earlier
    /// time than `start` crosses midnight.
    pub end: u16,
}

/// Minutes after midnight from `HH:MM`.
pub(crate) fn minutes(clock: &str) -> Option<u16> {
    let (hour, minute) = clock.split_once(':')?;
    let part = |text: &str, limit: u16| {
        (text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u16>().ok())
            .flatten()
            .filter(|value| *value < limit)
    };
    Some(part(hour, 24)? * 60 + part(minute, 60)?)
}

pub(crate) fn clock(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

impl Window {
    pub(crate) fn new(start: u16, end: u16) -> Option<Self> {
        (start < 1440 && end < 1440 && start != end).then_some(Self { start, end })
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (start, end) = value.split_once('-')?;
        Self::new(minutes(start)?, minutes(end)?)
    }

    fn value(self) -> String {
        format!("{}-{}", clock(self.start), clock(self.end))
    }

    /// The window at `now`, in the time zone of `now`.
    pub(crate) fn at<Zone: TimeZone>(self, now: DateTime<Zone>) -> Times {
        let zone = now.timezone();
        let today = now.date_naive();
        let now = now.with_timezone(&Utc);
        // The openings of yesterday to the day after tomorrow, in order.
        let spans = [-1i64, 0, 1, 2].into_iter().filter_map(|offset| {
            let date = shift(today, offset)?;
            let open = instant(&zone, date, self.start)?;
            let last = shift(date, i64::from(self.end < self.start))?;
            let mut close = instant(&zone, last, self.end)?;
            // The clock skipped the whole window. Keep its length.
            if close <= open {
                let length = (i64::from(self.end) - i64::from(self.start)).rem_euclid(1440);
                close = open + chrono::Duration::minutes(length);
            }
            Some((open, close))
        });
        let mut times = Times {
            open: false,
            opens_at: now,
            closes_at: now,
        };
        let (mut opens, mut closes) = (None, None);
        for (open, close) in spans {
            times.open |= open <= now && now < close;
            if open > now {
                opens.get_or_insert(open);
            }
            if close > now {
                closes.get_or_insert(close);
            }
        }
        times.opens_at = opens.unwrap_or(now);
        times.closes_at = closes.unwrap_or(now);
        times
    }
}

fn shift(date: NaiveDate, days: i64) -> Option<NaiveDate> {
    match u64::try_from(days) {
        Ok(days) => date.checked_add_days(Days::new(days)),
        Err(_) => date.checked_sub_days(Days::new(days.unsigned_abs())),
    }
}

/// A local wall clock time as an instant. A time that the clock shows twice
/// means the first one. A time that the clock skips moves forward by the gap.
fn instant<Zone: TimeZone>(zone: &Zone, date: NaiveDate, minute: u16) -> Option<Timestamp> {
    let local: NaiveDateTime =
        date.and_hms_opt(u32::from(minute / 60), u32::from(minute % 60), 0)?;
    if let Some(time) = zone.from_local_datetime(&local).earliest() {
        return Some(time.with_timezone(&Utc));
    }
    let before = chrono::Duration::hours(3);
    let time = zone.from_local_datetime(&(local - before)).earliest()?;
    Some(time.with_timezone(&Utc) + before)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Times {
    pub open: bool,
    /// The next opening after now.
    pub opens_at: Timestamp,
    /// The next closing after now.
    pub closes_at: Timestamp,
}

/// The stored windows by kind. A value that no longer parses is ignored.
pub(crate) async fn load(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<(&'static str, Window)>> {
    let keys: Vec<String> = KINDS
        .iter()
        .map(|(kind, _)| format!("{PREFIX}{kind}"))
        .collect();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
            .bind(keys)
            .fetch_all(db)
            .await?;
    Ok(KINDS
        .iter()
        .filter_map(|(kind, _)| {
            let (_, value) = rows
                .iter()
                .find(|(key, _)| key.strip_prefix(PREFIX) == Some(kind))?;
            Some((*kind, Window::parse(value)?))
        })
        .collect())
}

/// Whether `name` is the key of a window.
pub(crate) fn is_key(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|name| KINDS.iter().any(|(kind, _)| *kind == name))
}

/// Set or clear the window of one kind.
pub(crate) async fn save(
    conn: &mut PgConnection,
    kind: &str,
    window: Option<Window>,
) -> anyhow::Result<()> {
    let name = format!("{PREFIX}{kind}");
    Key::lookup(Scope::Server, &name)?;
    store(conn, &name, window.map(Window::value).as_deref()).await
}

/// Ask before a worker starts a job. `Some` is how long the job must wait.
pub(crate) async fn hold(
    pool: &PgPool,
    queue: Option<&str>,
    job: i64,
) -> sqlx::Result<Option<Duration>> {
    let Some((kind, _)) = KINDS.iter().find(|(_, name)| Some(*name) == queue) else {
        return Ok(None);
    };
    let Some((_, window)) = load(pool).await?.into_iter().find(|(name, _)| name == kind) else {
        return Ok(None);
    };
    let now = Utc::now();
    let times = window.at(now.with_timezone(&Local));
    if times.open {
        return Ok(None);
    }
    // One statement, so a request that arrives now is not lost.
    let held = sqlx::query(
        "UPDATE river_job SET metadata=metadata || '{\"window\":true}'::jsonb
         WHERE id=$1 AND NOT metadata ? 'requested'",
    )
    .bind(job)
    .execute(pool)
    .await?;
    Ok((held.rows_affected() == 1).then(|| (times.opens_at - now).to_std().unwrap_or_default()))
}

/// Whether a person waits for this job.
pub(crate) async fn requested(db: impl PgExecutor<'_>, job: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM river_job WHERE id=$1 AND metadata ? 'requested')",
    )
    .bind(job)
    .fetch_one(db)
    .await
}

// A person waits for these jobs: they run next and no window holds them.
const REQUEST: &str = "UPDATE river_job SET metadata=(metadata - 'window') || '{\"requested\":true}'::jsonb,
    priority=least(priority,$1::smallint),
    scheduled_at=CASE WHEN state='scheduled' AND metadata ? 'window' THEN now() ELSE scheduled_at END,
    state=CASE WHEN state='scheduled' AND metadata ? 'window' THEN 'available'::river_job_state ELSE state END
    WHERE state IN ('available','scheduled','pending','retryable','running')";

/// Mark one job as requested by a person. Does nothing for a finished job.
pub(crate) async fn request(db: impl PgExecutor<'_>, job: i64) -> sqlx::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!("{REQUEST} AND id=$2")))
        .bind(1_i16)
        .bind(job)
        .execute(db)
        .await?;
    Ok(())
}

/// Mark the music analysis jobs of one library as requested by a person. Its
/// songs come before those of others, and stay behind the job that finds them.
pub(crate) async fn request_analysis(db: impl PgExecutor<'_>, library: Uuid) -> sqlx::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "{REQUEST} AND queue='sonic' AND kind='sonic_analysis' AND args->>'id'=$2"
    )))
    .bind(2_i16)
    .bind(library.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Mark the waiting previews of one library as requested by a person. They
/// keep their low priority, so that a played file stays first.
pub(crate) async fn request_previews(db: impl PgExecutor<'_>, library: Uuid) -> sqlx::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "{REQUEST} AND kind='video_trickplay' AND args->>'library_id'=$2"
    )))
    .bind(4_i16)
    .bind(library.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Release the held jobs whose window is open or gone. River also releases
/// each one at the opening time that was known when it was held.
pub(crate) async fn wake(conn: &mut PgConnection, now: Timestamp) -> sqlx::Result<()> {
    let local = now.with_timezone(&Local);
    let windows = load(&mut *conn).await?;
    let open: Vec<&str> = KINDS
        .iter()
        .filter(|(kind, _)| {
            windows
                .iter()
                .find(|(name, _)| name == kind)
                .is_none_or(|(_, window)| window.at(local).open)
        })
        .map(|(_, queue)| *queue)
        .collect();
    sqlx::query(
        "UPDATE river_job SET state='available',scheduled_at=now(),metadata=metadata - 'window'
         WHERE state='scheduled' AND metadata ? 'window'
           AND (queue=ANY($1) OR metadata ? 'requested')",
    )
    .bind(open)
    .execute(conn)
    .await?;
    Ok(())
}

/// Evaluate the windows for a scheduler tick. `at` replaces the current time.
pub(super) async fn tick(pool: &PgPool, at: Option<Timestamp>) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    wake(&mut conn, at.unwrap_or_else(Utc::now)).await
}

#[cfg(test)]
mod tests {
    use super::{Times, Window};
    use crate::Timestamp;

    fn at(time: &str) -> Timestamp {
        format!("2026-03-{time}:00Z").parse().unwrap()
    }

    fn times(window: &str, now: &str) -> Times {
        Window::parse(window).unwrap().at(at(now))
    }

    #[test]
    fn a_window_includes_its_start_and_excludes_its_end() {
        for (now, open, opens, closes) in [
            ("10T00:59", false, "10T01:00", "10T07:00"),
            ("10T01:00", true, "11T01:00", "10T07:00"),
            ("10T07:00", false, "11T01:00", "11T07:00"),
        ] {
            let expected = Times {
                open,
                opens_at: at(opens),
                closes_at: at(closes),
            };
            assert_eq!(times("01:00-07:00", now), expected, "{now}");
        }
    }

    #[test]
    fn a_window_can_cross_midnight() {
        for (now, open) in [
            ("10T21:59", false),
            ("10T22:00", true),
            ("11T00:00", true),
            ("11T05:59", true),
            ("11T06:00", false),
        ] {
            assert_eq!(times("22:00-06:00", now).open, open, "{now}");
        }
    }
}
