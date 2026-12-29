//! A background pass over the songs reads those that changed since its last
//! round, kept in `passes`. Once a day it also walks through all
//! songs, a slice with each round, for what no change time showed.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

const SLICE: i64 = 10_000;

/// The songs that one round of a pass looks at.
pub struct Round {
    job: &'static str,
    started: DateTime<Utc>,
    /// What changed from here on is in this round. None on the first round.
    pub since: Option<DateTime<Utc>>,
    sweep_started: DateTime<Utc>,
    sweep_after: Option<Uuid>,
    pub songs: Vec<Uuid>,
}

/// A time before which every row that carries it is already committed: the
/// start of the oldest open transaction, or now.
pub async fn horizon(pool: &PgPool) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar(
        "SELECT least(clock_timestamp(),(SELECT min(xact_start) FROM pg_stat_activity
             WHERE datname=current_database() AND backend_type='client backend'))",
    )
    .fetch_one(pool)
    .await
}

/// The next round of a pass. It looks `back` minutes before the mark, which is
/// the horizon of the round before.
pub async fn begin(pool: &PgPool, job: &'static str, back: i32) -> sqlx::Result<Round> {
    let started = horizon(pool).await?;
    let (since, sweep_started, mut after): (Option<DateTime<Utc>>, DateTime<Utc>, Option<Uuid>) =
        sqlx::query_as(
            "SELECT r.marked_at-make_interval(mins=>$2),
             CASE WHEN r.job IS NULL
                 OR r.sweep_after IS NULL AND r.sweep_started_at<=$3-interval '1 day'
                 THEN $3 ELSE r.sweep_started_at END,
             CASE WHEN r.job IS NULL
                 OR r.sweep_after IS NULL AND r.sweep_started_at<=$3-interval '1 day'
                 THEN '00000000-0000-0000-0000-000000000000'::uuid ELSE r.sweep_after END
         FROM (SELECT) n
         LEFT JOIN passes r ON r.pass_type='round' AND r.job=$1",
        )
        .bind(job)
        .bind(back)
        .bind(started)
        .fetch_one(pool)
        .await?;
    let mut songs: Vec<Uuid> = Vec::new();
    if let Some(since) = since {
        // What can turn a song into one that a pass looks for, without an
        // edit of the song: its album, a published record or an unchanged
        // one that settles ten minutes later, a probe of its file, and
        // lookups that were switched on. An album brings its songs with it.
        songs = sqlx::query_scalar(
            "WITH changed AS MATERIALIZED (
                 SELECT e.id,e.kind FROM libraries l
                 JOIN entities e ON e.library_id=l.id AND e.changed_at>=$1
                 WHERE l.removed_at IS NULL AND l.kind='music' AND e.kind IN ('track','album')
                 UNION
                 SELECT e.id,e.kind FROM entity_metadata m
                 JOIN entities e ON e.id=m.entity_id AND e.kind IN ('track','album')
                 WHERE m.refreshed_at>=$1-interval '10 minutes')
             SELECT id FROM changed WHERE kind='track'
             UNION
             SELECT t.id FROM changed c JOIN entities t ON t.parent_id=c.id AND t.kind='track'
             WHERE c.kind='album'
             UNION
             SELECT s.entity_id FROM library_files f
             JOIN entity_files s ON s.file_id=f.id
             JOIN entities t ON t.id=s.entity_id AND t.kind='track'
             WHERE f.class='primary' AND f.probed_at>=$1
             UNION
             SELECT t.id FROM libraries_config c
             JOIN entities t ON t.library_id=c.library_id AND t.kind='track'
             WHERE c.key='metadata_lookups' AND c.value='true' AND c.updated_at>=$1",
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
    pub async fn finish(self, pool: &PgPool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO passes(pass_type,changes,job,marked_at,sweep_started_at,sweep_after)
             VALUES('round',0,$1,$2,$3,$4) ON CONFLICT(job) WHERE pass_type='round' DO UPDATE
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

/// For a check that reads what changed since its last round, and once a day
/// more than that. The mark is in `passes`.
pub struct Since {
    job: &'static str,
    now: DateTime<Utc>,
    full: DateTime<Utc>,
    /// None for the daily read.
    pub since: Option<DateTime<Utc>>,
}

pub async fn since(pool: &PgPool, job: &'static str) -> sqlx::Result<Since> {
    let now = horizon(pool).await?;
    let mark: Option<(DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT marked_at,sweep_started_at FROM passes
         WHERE pass_type='round' AND job=$1 AND sweep_started_at>$2-interval '1 day'",
    )
    .bind(job)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(Since {
        job,
        now,
        full: mark.map_or(now, |(_, full)| full),
        since: mark.map(|(marked, _)| marked - chrono::Duration::minutes(1)),
    })
}

impl Since {
    /// Move the mark. A round that did not get here is read again.
    pub async fn finish(self, pool: &PgPool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO passes(pass_type,changes,job,marked_at,sweep_started_at)
             VALUES('round',0,$1,$2,$3) ON CONFLICT(job) WHERE pass_type='round' DO UPDATE
             SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at",
        )
        .bind(self.job)
        .bind(self.now)
        .bind(self.full)
        .execute(pool)
        .await?;
        Ok(())
    }
}
