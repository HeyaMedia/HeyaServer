//! A background pass over the songs reads those that changed since its last
//! round, kept in `background_rounds`. Once a day it also walks through all
//! songs, a slice with each round, for what no change time showed.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

const SLICE: i64 = 10_000;

/// The songs that one round of a pass looks at.
pub(crate) struct Round {
    job: &'static str,
    started: DateTime<Utc>,
    /// What changed from here on is in this round. None on the first round.
    pub(crate) since: Option<DateTime<Utc>>,
    sweep_started: DateTime<Utc>,
    sweep_after: Option<Uuid>,
    pub(crate) songs: Vec<Uuid>,
}

/// The next round of a pass. It looks `back` minutes before the mark, since a
/// row can commit a while after the time that it carries.
pub(crate) async fn begin(pool: &PgPool, job: &'static str, back: i32) -> sqlx::Result<Round> {
    let (started, since, sweep_started, mut after): (
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT n.now,r.marked_at-make_interval(mins=>$2),
             CASE WHEN r.job IS NULL
                 OR r.sweep_after IS NULL AND r.sweep_started_at<=n.now-interval '1 day'
                 THEN n.now ELSE r.sweep_started_at END,
             CASE WHEN r.job IS NULL
                 OR r.sweep_after IS NULL AND r.sweep_started_at<=n.now-interval '1 day'
                 THEN '00000000-0000-0000-0000-000000000000'::uuid ELSE r.sweep_after END
         FROM (SELECT clock_timestamp() AS now) n
         LEFT JOIN background_rounds r ON r.job=$1",
    )
    .bind(job)
    .bind(back)
    .fetch_one(pool)
    .await?;
    let mut songs: Vec<Uuid> = Vec::new();
    if let Some(since) = since {
        // An album that changed brings its songs with it.
        songs = sqlx::query_scalar(
            "WITH changed AS MATERIALIZED (
                 SELECT e.id,e.kind FROM libraries l
                 JOIN entities e ON e.library_id=l.id AND e.changed_at>=$1
                 WHERE l.removed_at IS NULL AND l.kind='music' AND e.kind IN ('track','album'))
             SELECT id FROM changed WHERE kind='track'
             UNION
             SELECT t.id FROM changed c JOIN entities t ON t.parent_id=c.id AND t.kind='track'
             WHERE c.kind='album'",
        )
        .bind(since)
        .fetch_all(pool)
        .await?;
    }
    if let Some(last) = after {
        let slice: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM entities WHERE kind='track' AND available AND id>$1
             ORDER BY id LIMIT $2",
        )
        .bind(last)
        .bind(SLICE)
        .fetch_all(pool)
        .await?;
        after = slice
            .last()
            .copied()
            .filter(|_| slice.len() as i64 == SLICE);
        songs.extend(slice);
        songs.sort_unstable();
        songs.dedup();
    }
    Ok(Round {
        job,
        started,
        since,
        sweep_started,
        sweep_after: after,
        songs,
    })
}

impl Round {
    /// Move the mark. A round that is not finished is read again.
    pub(crate) async fn finish(self, pool: &PgPool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO background_rounds(job,marked_at,sweep_started_at,sweep_after)
             VALUES($1,$2,$3,$4) ON CONFLICT(job) DO UPDATE
             SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at,
                 sweep_after=excluded.sweep_after",
        )
        .bind(self.job)
        .bind(self.started)
        .bind(self.sweep_started)
        .bind(self.sweep_after)
        .execute(pool)
        .await?;
        Ok(())
    }
}
