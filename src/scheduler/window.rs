//! Work hours. Outside the configured UTC window the server holds the heavy job
//! queues. It acts when the window closes or opens, or when the settings
//! change, and resumes only the queues that it paused.
//!
//! Server-wide `config` rows keep the state across restarts. `work_hours_held`
//! names the queues that the window paused. `work_hours_applied` records the
//! closed period that the server last acted on: the time it ends and the queues
//! it covered.

use anyhow::Result;
use riverqueue::Client;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::{
    Timestamp,
    jobs::settings::store,
    keys::{Key, Scope},
};

/// The queues that work hours can cover, in the order that answers list them.
pub(crate) const QUEUES: [&str; 4] = ["sonic", "markers", "audio_preparation", "video_preparation"];

const ENABLED: &str = "work_hours_enabled";
const START: &str = "work_hours_start";
const END: &str = "work_hours_end";
const COVERED: &str = "work_hours_queues";
const HELD: &str = "work_hours_held";
const APPLIED: &str = "work_hours_applied";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub enabled: bool,
    /// Minutes after midnight UTC. The window includes this minute.
    pub start: u16,
    /// Minutes after midnight UTC. The window excludes this minute.
    pub end: u16,
    pub queues: Vec<&'static str>,
}

/// The settings and what follows from them at one time.
pub(crate) struct State {
    pub settings: Settings,
    /// Always true while work hours are off.
    pub open: bool,
    pub held: Vec<&'static str>,
    /// Null while work hours are off.
    pub next_change: Option<Timestamp>,
}

/// Whether the window from `start` to `end` is open at `now`, and when that
/// next changes. A window with `start` after `end` crosses midnight.
fn evaluate(start: u16, end: u16, now: Timestamp) -> (bool, Timestamp) {
    const DAY: i64 = 86_400;
    let seconds = now.timestamp().rem_euclid(DAY);
    let minute = (seconds / 60) as u16;
    let open = if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    };
    let boundary = i64::from(if open { end } else { start }) * 60;
    // Zero means a full day: the change at this very second already happened.
    let wait = match (boundary - seconds).rem_euclid(DAY) {
        0 => DAY,
        wait => wait,
    };
    let next = Timestamp::from_timestamp(now.timestamp() + wait, 0).unwrap_or(now);
    (open, next)
}

/// The known names in a comma-separated list, in their usual order.
fn names(list: &str) -> Vec<&'static str> {
    QUEUES
        .into_iter()
        .filter(|queue| list.split(',').any(|name| name == *queue))
        .collect()
}

struct Stored(Vec<(String, String)>);

impl Stored {
    async fn read(conn: &mut PgConnection) -> sqlx::Result<Self> {
        sqlx::query_as("SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1)")
            .bind([ENABLED, START, END, COVERED, HELD, APPLIED].as_slice())
            .fetch_all(conn)
            .await
            .map(Self)
    }

    /// Ignore a stored value that no longer parses.
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, raw)| {
                key == name
                    && Key::lookup(Scope::Server, key).is_ok_and(|key| key.parse(raw).is_ok())
            })
            .map(|(_, raw)| raw.as_str())
    }

    fn settings(&self) -> Settings {
        let minute = |name, default| {
            self.get(name)
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(default)
        };
        let (start, end) = (minute(START, 60), minute(END, 420));
        Settings {
            enabled: self.get(ENABLED) == Some("true") && start != end,
            start,
            end,
            queues: self.get(COVERED).map_or_else(|| QUEUES.to_vec(), names),
        }
    }

    fn held(&self) -> Vec<&'static str> {
        self.get(HELD).map_or_else(Vec::new, names)
    }
}

pub(crate) async fn state(conn: &mut PgConnection, now: Timestamp) -> sqlx::Result<State> {
    let stored = Stored::read(conn).await?;
    let settings = stored.settings();
    let (open, next_change) = if settings.enabled {
        let (open, next) = evaluate(settings.start, settings.end, now);
        (open, Some(next))
    } else {
        (true, None)
    };
    Ok(State {
        held: stored.held(),
        settings,
        open,
        next_change,
    })
}

/// Store new settings. Call `apply` in the same transaction.
pub(crate) async fn save(tx: &mut Transaction<'_, Postgres>, settings: &Settings) -> Result<()> {
    lock(tx).await?;
    for (name, value) in [
        (ENABLED, settings.enabled.to_string()),
        (START, settings.start.to_string()),
        (END, settings.end.to_string()),
        (COVERED, settings.queues.join(",")),
    ] {
        store(tx, name, Some(&value)).await?;
    }
    Ok(())
}

/// Pause or resume what changed since the last call. Does nothing otherwise.
pub(crate) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    jobs: &Client,
    now: Timestamp,
) -> Result<()> {
    lock(tx).await?;
    let stored = Stored::read(tx).await?;
    let settings = stored.settings();
    // The end of the closed period, if the window is closed now.
    let until = settings
        .enabled
        .then(|| evaluate(settings.start, settings.end, now))
        .and_then(|(open, next)| (!open).then_some(next));
    let applied = stored.get(APPLIED);
    let mut held = stored.held();
    if until.is_none() && applied.is_none() && held.is_empty() {
        return Ok(());
    }
    let queues: Vec<(String, bool)> = sqlx::query_as(
        "SELECT name,paused_at IS NOT NULL FROM river_queue WHERE name=ANY($1) ORDER BY name",
    )
    .bind(QUEUES.as_slice())
    .fetch_all(&mut **tx)
    .await?;
    let paused = |name: &str| {
        queues
            .iter()
            .find(|(queue, _)| queue == name)
            .map(|(_, paused)| *paused)
    };
    // A queue that no worker has registered yet is covered once it appears.
    let covered: Vec<&str> = match until {
        Some(_) => settings
            .queues
            .iter()
            .copied()
            .filter(|name| paused(name).is_some())
            .collect(),
        None => Vec::new(),
    };
    let next = until.map(|until| format!("{};{}", until.timestamp(), covered.join(",")));
    if applied == next.as_deref() {
        return Ok(());
    }
    // Queues this closed period already covers. A recorded end in the past means
    // that the window opened since, so this is a new closing.
    let before = applied
        .and_then(|value| value.split_once(';'))
        .filter(|(end, _)| end.parse().is_ok_and(|end: i64| end > now.timestamp()))
        .map_or_else(Vec::new, |(_, list)| names(list));

    let keep = |name: &&str| until.is_some() && settings.queues.contains(name);
    for name in held.iter().copied().filter(|name| !keep(name)) {
        if paused(name) == Some(true) {
            jobs.queues().resume(name).tx(&mut *tx).await?;
            tracing::info!(queue = name, "work hours resumed a queue");
        }
    }
    held.retain(keep);
    for name in covered {
        if !before.contains(&name) && paused(name) == Some(false) {
            jobs.queues().pause(name).tx(&mut *tx).await?;
            tracing::info!(queue = name, "work hours paused a queue");
            if !held.contains(&name) {
                held.push(name);
            }
        }
    }
    let held: Vec<_> = QUEUES.into_iter().filter(|q| held.contains(q)).collect();
    let held = (!held.is_empty()).then(|| held.join(","));
    store(tx, HELD, held.as_deref()).await?;
    store(tx, APPLIED, next.as_deref()).await
}

/// An administrator paused or resumed this queue. It is theirs from now on, so
/// opening the window leaves it as it is.
pub(crate) async fn release(tx: &mut Transaction<'_, Postgres>, queue: &str) -> Result<()> {
    lock(tx).await?;
    let mut held = Stored::read(tx).await?.held();
    if !held.contains(&queue) {
        return Ok(());
    }
    held.retain(|name| *name != queue);
    let held = (!held.is_empty()).then(|| held.join(","));
    store(tx, HELD, held.as_deref()).await
}

/// Serialize every change of the held queues until the transaction ends.
async fn lock(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.work_hours',0))")
        .execute(conn)
        .await?;
    Ok(())
}

/// Evaluate the window for a scheduler tick. `at` replaces the current time.
pub(super) async fn tick(pool: &PgPool, jobs: &Client, at: Option<Timestamp>) -> Result<()> {
    let mut tx = riverqueue::database::begin_postgres(pool).await?;
    // Another cron process that holds the scheduler lock does this tick.
    if !super::lock_dispatch(&mut tx).await? {
        return Ok(());
    }
    let now = match at {
        Some(at) => at,
        None => {
            sqlx::query_scalar("SELECT now()")
                .fetch_one(&mut *tx)
                .await?
        }
    };
    apply(&mut tx, jobs, now).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{QUEUES, evaluate, names};
    use crate::Timestamp;

    fn at(time: &str) -> Timestamp {
        format!("2026-03-{time}:00Z").parse().unwrap()
    }

    #[test]
    fn a_window_includes_its_start_and_excludes_its_end() {
        for (now, open, next) in [
            ("10T00:59", false, "10T01:00"),
            ("10T01:00", true, "10T07:00"),
            ("10T06:59", true, "10T07:00"),
            ("10T07:00", false, "11T01:00"),
        ] {
            assert_eq!(evaluate(60, 420, at(now)), (open, at(next)), "{now}");
        }
    }

    #[test]
    fn a_window_can_cross_midnight() {
        for (now, open, next) in [
            ("10T21:59", false, "10T22:00"),
            ("10T22:00", true, "11T06:00"),
            ("10T23:59", true, "11T06:00"),
            ("11T00:00", true, "11T06:00"),
            ("11T05:59", true, "11T06:00"),
            ("11T06:00", false, "11T22:00"),
        ] {
            assert_eq!(evaluate(1320, 360, at(now)), (open, at(next)), "{now}");
        }
        assert_eq!(evaluate(1439, 0, at("10T23:59")), (true, at("11T00:00")));
        assert_eq!(evaluate(1439, 0, at("11T00:00")), (false, at("11T23:59")));
    }

    #[test]
    fn lists_keep_known_queues_in_their_usual_order() {
        assert_eq!(names("markers,artwork,sonic"), ["sonic", "markers"]);
        assert_eq!(names(&QUEUES.join(",")), QUEUES);
    }
}
