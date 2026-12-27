//! Artwork has two independent streams. New editions should not wait behind
//! the initial library walk, and the walk must make progress during imports.
use super::{Target, Task};
use anyhow::Result;
use chrono::{DateTime, Utc};
use riverqueue::Client;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{io::ErrorKind, time::Duration};
use uuid::Uuid;

const WINDOW: i64 = 32;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Position {
    // None marks a completed initial walk. New files are covered by changes.
    after: Option<Uuid>,
    changed: (DateTime<Utc>, Uuid),
}

impl Position {
    async fn load(now: DateTime<Utc>) -> Result<Self> {
        let path = crate::storage::dir("artwork").join(".warm-cursor");
        match tokio::fs::read(path).await {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(position) if position.changed.0 <= now => return Ok(position),
                _ => tracing::warn!("restarting artwork walk after invalid checkpoint"),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            after: Some(Uuid::nil()),
            changed: (now - chrono::Duration::minutes(15), Uuid::nil()),
        })
    }

    async fn save(self) -> Result<()> {
        tokio::task::spawn_blocking(move || -> Result<()> {
            let root = crate::storage::dir("artwork");
            std::fs::create_dir_all(&root)?;
            let mut file = tempfile::NamedTempFile::new_in(&root)?;
            serde_json::to_writer(&mut file, &self)?;
            file.persist(root.join(".warm-cursor"))?;
            Ok(())
        })
        .await?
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
    WHERE (p.kind<>'episode' OR (SELECT true FROM entities_details d
        WHERE d.entity_id=p.item_id AND d.key='artwork_still' LIMIT 1))
      AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='artwork_warm'
        AND j.args @> jsonb_build_object('item_id',p.item_id,'stamp',p.stamp))
    ) SELECT p.library_id,p.item_id,p.changed_at,t.stamp
      FROM page p LEFT JOIN todo t ON t.item_id=p.item_id";

async fn advance(
    pool: &PgPool,
    client: &Client,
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
                Task::Artwork
                    .enqueue(
                        client,
                        Target {
                            library_id: row.library_id,
                            item_id: row.item_id,
                            stamp,
                        },
                    )
                    .await?;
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
    let slots = (WINDOW - outstanding).min(16) as usize;
    let previous = Position::load(now).await?;
    let mut cursor = previous.clone();
    if slots < 2 && cursor.after.is_some() {
        return Ok(());
    }
    let reserved = if cursor.after.is_some() {
        slots.div_ceil(3)
    } else {
        0
    };
    let share = slots - reserved;
    // During a large import, serve the newest changes without jumping the
    // durable cursor past work that has not been submitted yet.
    let mut used = 0;
    if share >= 2 && cursor.changed.0 < now - chrono::Duration::minutes(1) {
        let mut newest = cursor.clone();
        newest.changed = (now - chrono::Duration::seconds(30), Uuid::nil());
        used = advance(pool, client, &mut newest, true, share / 2).await?;
    }
    used += advance(pool, client, &mut cursor, true, share - used).await?;
    advance(pool, client, &mut cursor, false, slots - used).await?;
    if cursor != previous {
        // Insertions have committed. Crashing before the atomic rename merely
        // replays a bounded window, protected by River's unique job keys.
        cursor.save().await?;
    }
    Ok(())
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
