//! Artwork has two independent streams. New editions should not wait behind
//! the initial library walk, and the walk must make progress during imports.
use super::Target;
use crate::{http, jobs::settings};
use anyhow::Result;
use chrono::{DateTime, Utc};
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout,
    jiff::{SignedDuration, Timestamp},
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, postgres::PgAdvisoryLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// So many jobs wait at most.
const WINDOW: i64 = 6;
/// So many titles are found at a time.
const SLOTS: usize = 16;
/// So many titles are in one job. Each job costs several commits, and most
/// titles only take a few hundredths of a second.
const GROUP: usize = 8;
/// A job gives the rest away after this time, long before it is stopped.
const TURN: Duration = Duration::from_secs(240);
/// A failed image source stays in the negative cache for ten minutes.
const AGAIN: Duration = Duration::from_secs(11 * 60);
const POSITION: &str = "artwork_position";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Position {
    // None marks a completed initial walk. New files are covered by changes.
    after: Option<Uuid>,
    changed: (DateTime<Utc>, Uuid),
}

impl Position {
    async fn load(pool: &PgPool, now: DateTime<Utc>) -> Result<Self> {
        let known: Option<String> =
            sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
                .bind(POSITION)
                .fetch_optional(pool)
                .await?;
        let known = known.and_then(|value| serde_json::from_str::<Self>(&value).ok());
        Ok(known
            .filter(|position| position.changed.0 <= now)
            .unwrap_or(Self {
                after: Some(Uuid::nil()),
                changed: (now - chrono::Duration::minutes(15), Uuid::nil()),
            }))
    }

    /// With the jobs in one commit: after a sudden stop both are there, or none.
    async fn save(&self, conn: &mut PgConnection) -> Result<()> {
        sqlx::query(
            "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
             ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=clock_timestamp()",
        )
        .bind(POSITION)
        .bind(serde_json::to_string(self)?)
        .execute(conn)
        .await?;
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct Candidate {
    item_id: Uuid,
    library_id: Uuid,
    changed_at: DateTime<Utc>,
    stamp: Option<String>,
}

// Bound the scan *before* checking stills and River's args GIN index. Return
// a null stamp for a skipped item so even a page of duplicates advances.
const PAGE_SQL: &str = "WITH page AS MATERIALIZED (
    SELECT e.library_id,e.id item_id,e.changed_at,e.kind,
           coalesce((SELECT m.document_key FROM entity_metadata m WHERE m.entity_id=e.id
                     AND m.refreshed_at>=e.changed_at), e.changed_at::text) stamp";
const KINDS_SQL: &str = "e.available
      AND e.kind IN ('movie','series','album','artist','book','audiobook','season','episode')";
// Keep NOT EXISTS in the WHERE clause so PostgreSQL can use an indexed
// anti join instead of scanning the job table for each candidate.
const FILTER_SQL: &str = "), todo AS MATERIALIZED (
    SELECT p.item_id,p.stamp FROM page p
    WHERE (p.kind<>'episode' OR (SELECT true FROM entity_fields d
        WHERE d.field_type='detail' AND d.entity_id=p.item_id AND d.key='artwork_still' LIMIT 1))
      AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='artwork_warm'
        AND j.args @> jsonb_build_object('item_id',p.item_id,'stamp',p.stamp))
      AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='artwork_warm'
        AND j.args @> jsonb_build_object('more',
            jsonb_build_array(jsonb_build_object('item_id',p.item_id,'stamp',p.stamp))))
    ) SELECT p.library_id,p.item_id,p.changed_at,t.stamp
      FROM page p LEFT JOIN todo t ON t.item_id=p.item_id";

async fn advance(
    pool: &PgPool,
    found: &mut Vec<Target>,
    position: &mut Position,
    recent: bool,
    limit: usize,
) -> Result<usize> {
    let mut enqueued = 0;
    // Skip runs of old jobs quickly without monopolizing the database.
    for page in [32, 64, 128, 256] {
        if enqueued >= limit {
            break;
        }
        let rows: Vec<Candidate> = if recent {
            let sql = format!(
                // Each library for its own next ones: the index holds the times
                // of one library in order, and not those of all.
                "{PAGE_SQL}
                FROM libraries l CROSS JOIN LATERAL (
                    SELECT e.id,e.library_id,e.kind,e.changed_at FROM entities e
                    WHERE e.library_id=l.id AND {KINDS_SQL}
                      AND e.changed_at>=$1 AND (e.changed_at,e.id)>($1,$2)
                      AND e.changed_at<now()-interval '5 seconds'
                    ORDER BY e.changed_at,e.id LIMIT {page}) e
                WHERE l.removed_at IS NULL ORDER BY e.changed_at,e.id LIMIT {page}
                {FILTER_SQL} ORDER BY p.changed_at,p.item_id"
            );
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(position.changed.0)
                .bind(position.changed.1)
                .fetch_all(pool)
                .await?
        } else if let Some(after) = position.after {
            let sql = format!(
                "{PAGE_SQL} FROM entities e JOIN libraries l ON l.id=e.library_id
                WHERE l.removed_at IS NULL AND {KINDS_SQL} AND e.id>$1 ORDER BY e.id LIMIT {page}
                {FILTER_SQL} ORDER BY p.item_id"
            );
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(after)
                .fetch_all(pool)
                .await?
        } else {
            break;
        };
        let end = rows.len() < page;
        for row in rows {
            if let Some(stamp) = row.stamp {
                // Both streams can come to the same title.
                if !found.iter().any(|t| t.item_id == row.item_id) {
                    found.push(Target {
                        library_id: row.library_id,
                        item_id: row.item_id,
                        stamp,
                    });
                }
                enqueued += 1;
            }
            if recent {
                position.changed = (row.changed_at, row.item_id);
            } else {
                position.after = Some(row.item_id);
            }
            if enqueued == limit {
                return Ok(enqueued);
            }
        }
        if end {
            if !recent {
                position.after = None;
            }
            break;
        }
    }
    Ok(enqueued)
}

async fn fill(pool: &PgPool, client: &Client, lock: &PgAdvisoryLock) -> Result<()> {
    if !crate::operations::preparation_space().await {
        return Ok(());
    }
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(());
    };
    let (now, outstanding, paused): (DateTime<Utc>, i64, bool) = sqlx::query_as(
        "SELECT now(), (SELECT count(*) FROM (SELECT FROM river_job WHERE queue='artwork'
            AND state IN ('available','running','scheduled','retryable','pending') LIMIT $1) jobs),
            EXISTS (SELECT FROM river_queue WHERE name='artwork' AND paused_at IS NOT NULL)",
    )
    .bind(WINDOW)
    .fetch_one(pool)
    .await?;
    if paused || outstanding >= WINDOW {
        return Ok(());
    }
    let slots = SLOTS;
    let previous = Position::load(pool, now).await?;
    let mut cursor = previous.clone();
    let reserved = if cursor.after.is_some() {
        slots.div_ceil(3)
    } else {
        0
    };
    let share = slots - reserved;
    // During a large import, serve the newest changes without jumping the
    // durable cursor past work that has not been submitted yet.
    let mut used = 0;
    let mut found = Vec::new();
    if cursor.changed.0 < now - chrono::Duration::minutes(1) {
        let mut newest = cursor.clone();
        newest.changed = (now - chrono::Duration::seconds(30), Uuid::nil());
        used = advance(pool, &mut found, &mut newest, true, share / 2).await?;
    }
    used += advance(pool, &mut found, &mut cursor, true, share - used).await?;
    advance(pool, &mut found, &mut cursor, false, slots - used).await?;
    if cursor == previous && found.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let mut found = found.into_iter().peekable();
    while found.peek().is_some() {
        if let Some(group) = WarmImages::of(found.by_ref().take(GROUP)) {
            client.insert(group).opts(options()).tx(&mut tx).await?;
        }
    }
    cursor.save(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Some titles in one job. The first one stands where a job of one title has
/// it, so that Administration names it.
#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "artwork_warm")]
pub(super) struct WarmImages {
    #[serde(flatten)]
    first: Target,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    more: Vec<Target>,
}

impl WarmImages {
    pub(super) fn of(mut titles: impl Iterator<Item = Target>) -> Option<Self> {
        Some(Self {
            first: titles.next()?,
            more: titles.collect(),
        })
    }
}

fn options() -> InsertOpts {
    InsertOpts::default()
        .with_queue("artwork")
        .with_priority(2)
        .with_max_attempts(3)
}

/// How far a group came.
struct Done {
    prepared: usize,
    /// Each of these gets a job of its own, so that it fails alone.
    failed: Vec<Target>,
    /// Those that it did not come to.
    rest: Vec<Target>,
}

async fn work(pool: &PgPool, titles: Vec<Target>) -> Result<Done> {
    let began = Instant::now();
    let mut done = Done {
        prepared: 0,
        failed: Vec::new(),
        rest: Vec::new(),
    };
    let mut titles = titles.into_iter();
    for title in titles.by_ref() {
        // Somebody waits for the server, or the job takes long.
        if began.elapsed() > TURN || http::in_use(pool).await? {
            done.rest.push(title);
            break;
        }
        let warm = http::warm_artwork(pool, title.library_id, title.item_id);
        match crate::library::volume::pulse::guarded(warm).await {
            Ok(count) => done.prepared += count,
            Err(error) if crate::library::volume::unreachable(&error) => {
                done.rest.push(title);
                break;
            }
            Err(error) => {
                let cause = super::cause(&error);
                tracing::debug!(item_id = %title.item_id, %cause, "artwork is tried again");
                done.failed.push(title);
            }
        }
    }
    done.rest.extend(titles);
    Ok(done)
}

impl Worker<WarmImages> for super::Runner {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<WarmImages>) -> WorkerTimeout {
        settings::timeout("artwork_warm")
    }

    fn next_retry(
        &self,
        _: &Job<WarmImages>,
        _: &riverqueue::WorkError,
        _: Timestamp,
    ) -> Option<Duration> {
        Some(AGAIN)
    }

    async fn work(&self, ctx: WorkContext, job: Job<WarmImages>) -> Result<WorkOutcome> {
        const SOON: Duration = Duration::from_secs(60);
        let queue = Some(job.row.queue.as_str());
        if let Some(wait) = crate::scheduler::window::hold(&self.0, queue, job.id()).await? {
            return Ok(WorkOutcome::Snooze(wait));
        }
        if http::in_use(&self.0).await? {
            return Ok(WorkOutcome::Snooze(SOON));
        }
        let WarmImages { first, more } = job.args;
        let alone = more.is_empty();
        let many = more.len() + 1;
        let titles = std::iter::once(first).chain(more).collect();
        let done = tokio::select! {
            _ = ctx.cancellation_token().cancelled() => return Err(crate::library::interrupted()),
            result = crate::background::job(work(&self.0, titles)) => result?,
        };
        if done.rest.len() == many {
            return Ok(WorkOutcome::Snooze(SOON));
        }
        anyhow::ensure!(!alone || done.failed.is_empty(), "artwork_warm failed");
        // What is left goes into new jobs before this one ends. A sudden stop
        // in between does the group once more and loses nothing.
        let later = |wait: Duration| {
            let wait = SignedDuration::from_secs(wait.as_secs().cast_signed());
            options().with_scheduled_at(Timestamp::now() + wait)
        };
        let mut tx = self.0.begin().await?;
        let client = Client::builder(self.0.clone()).build()?;
        if let Some(rest) = WarmImages::of(done.rest.into_iter()) {
            client.insert(rest).opts(later(SOON)).tx(&mut tx).await?;
        }
        for title in done.failed {
            let one = WarmImages {
                first: title,
                more: Vec::new(),
            };
            client.insert(one).opts(later(AGAIN)).tx(&mut tx).await?;
        }
        tx.commit().await?;
        ctx.record_output(serde_json::json!({"prepared":done.prepared}))?;
        Ok(WorkOutcome::Complete)
    }
}

pub(in crate::jobs) async fn maintain(pool: &PgPool) -> Result<()> {
    let lock = PgAdvisoryLock::new("heya:artwork:enqueue");
    let client = Client::builder(pool.clone()).build()?;
    let mut timer = tokio::time::interval(Duration::from_secs(3));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if let Err(error) = fill(pool, &client, &lock).await {
            tracing::warn!(%error, "could not queue artwork");
        }
    }
}
