use anyhow::{Context, Result, ensure};
use riverqueue::{CronSchedule, CronTimeZone, PeriodicSchedule, jiff::Timestamp};

pub fn next(expression: &str, now: i64) -> Result<i64> {
    ensure!(
        expression.len() <= 128 && expression.split_whitespace().count() == 5,
        "expected five UTC cron fields"
    );
    let cron = CronSchedule::parse(expression)?.with_time_zone(CronTimeZone::Utc);
    Ok(cron
        .next(Timestamp::from_second(now)?)
        .context("no future occurrence")?
        .as_second())
}
