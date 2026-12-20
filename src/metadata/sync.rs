//! Independent, replayable cursors. Persist page effects and the cursor in
//! the same transaction. Use one session lock across a pass, no idle HTTP
//! transactions, and no per-receipt polling during ordinary operation.
use super::{display_links, hierarchy, items, recovery, snapshots};
use anyhow::{Result, ensure};
use heya_metadata_client::{
    Client, Error, Uuid,
    api::Cursor,
};
use serde::Serialize;
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{collections::HashSet, time::Duration};

#[derive(Default, Serialize, schemars::JsonSchema)]
#[schemars(rename = "SyncReport")]
pub struct Report {
    busy: bool,
    submitted: usize,
    completed: usize,
    changes: usize,
    reads: usize,
    hierarchy: hierarchy::Report,
    display_links: usize,
}

fn cursor(id: Option<Uuid>, after: i64) -> Cursor {
    Cursor {
        stream_id: id,
        after: Some(after),
        limit: Some(500),
    }
}
fn reset(err: &Error) -> bool {
    matches!(err,Error::Service{status:409,code,..} if code=="reset_cursor")
}

async fn recover_pending(pool: &PgPool, client: &Client, integrated: bool) -> Result<usize> {
    // Capture the head before marking outstanding receipts. A completion
    // racing this write can also be replayed after the captured head.
    let first = client.completions(&Cursor { limit: Some(1), ..Default::default() }).await?;
    ensure!(!first.stream_id.is_nil() && first.head >= 0, "invalid private stream");
    let mut tx = pool.begin().await?;
    recovery::mark_receipts(&mut tx).await?;
    sqlx::query("UPDATE metadata_sync SET private_id=$1, private_after=$2")
        .bind(first.stream_id)
        .bind(first.head)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    recovery::receipts(pool, client, integrated).await
}

async fn completions(pool: &PgPool, client: &Client, integrated: bool) -> Result<usize> {
    let (id, after, pending, queued): (Option<Uuid>, i64, bool, bool) = sqlx::query_as(
        "SELECT private_id,private_after,
        EXISTS(SELECT FROM metadata_item WHERE state='pending' AND due<=now()),
        EXISTS(SELECT FROM metadata_item WHERE state='queued' AND due<=now()) FROM metadata_sync",
    )
    .fetch_one(pool)
    .await?;
    if id.is_none() && (pending || queued) {
        return recover_pending(pool, client, integrated).await;
    }
    if !pending {
        return Ok(0);
    }
    let mut c = cursor(id, after);
    let mut count = recovery::receipts(pool, client, integrated).await?;
    for _ in 0..10 {
        let page = match client.completions(&c).await {
            Err(e) if reset(&e) => return Ok(count + recover_pending(pool, client, integrated).await?),
            other => other?,
        };
        ensure!(
            c.stream_id == Some(page.stream_id)
                && page.next >= c.after.unwrap_or_default()
                && page.next <= page.head,
            "invalid completion cursor"
        );
        validate_page(&c, page.next, page.head, page.completions.iter().map(|event| event.seq))?;
        if Some(page.next) == c.after {
            break;
        }
        let mut tx = pool.begin().await?;
        for event in page.completions {
            count += items::apply(&mut tx, &[], &event.result, integrated).await?;
        }
        sqlx::query("UPDATE metadata_sync SET private_after=$1")
            .bind(page.next)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if page.next == page.head {
            break;
        }
        c.after = Some(page.next);
    }
    Ok(count)
}

fn validate_page(c: &Cursor, next: i64, head: i64, sequence: impl Iterator<Item = i64>) -> Result<()> {
    let mut prior = c.after.unwrap_or_default();
    for seq in sequence {
        ensure!(seq > prior && seq <= next, "invalid metadata event order");
        prior = seq;
    }
    ensure!(prior == next && (next == head || Some(next) != c.after), "incomplete metadata page");
    Ok(())
}

async fn changes(
    pool: &PgPool, client: &Client, force: bool, integrated: bool, editions: &mut hierarchy::EditionCache,
) -> Result<usize> {
    if integrated && snapshots::resume(pool, client).await? {
        return Ok(0);
    }
    let (id, after, due): (Option<Uuid>, i64, bool) =
        sqlx::query_as("SELECT catalog_id,catalog_after,next_poll<=now() FROM metadata_sync")
            .fetch_one(pool)
            .await?;
    if !force && !due {
        return Ok(0);
    }
    let mut c = cursor(id, after);
    let mut count = 0;
    for _ in 0..10 {
        let page = if c.stream_id.is_none() {
            None
        } else {
            match client.changes(&c).await {
                Err(e) if reset(&e) => None,
                other => Some(other?),
            }
        };
        let Some(page) = page else {
            let first = client
                .changes(&Cursor {
                    limit: Some(1),
                    ..Default::default()
                })
                .await?;
            ensure!(!first.stream_id.is_nil() && first.head >= 0, "invalid catalog stream");
            if integrated {
                sqlx::query(
                    "UPDATE metadata_recovery SET stream_id=$1,head=$2,reset_revision=$3,
                        after_id=NULL,after_language=NULL",
                )
                .bind(first.stream_id)
                .bind(first.head)
                .bind(c.stream_id.is_some())
                .execute(pool)
                .await?;
                snapshots::resume(pool, client).await?;
                return Ok(count);
            }
            snapshots::reconcile(pool, client, c.stream_id.is_some(), false).await?;
            sqlx::query("UPDATE metadata_sync SET catalog_id=$1,catalog_after=$2,next_poll=now()")
                .bind(first.stream_id)
                .bind(first.head)
                .execute(pool)
                .await?;
            c = cursor(Some(first.stream_id), first.head);
            continue;
        };
        ensure!(
            Some(page.stream_id) == c.stream_id
                && page.next >= c.after.unwrap_or_default()
                && page.next <= page.head,
            "invalid change cursor"
        );
        validate_page(&c, page.next, page.head, page.changes.iter().map(|event| event.seq))?;
        let mut tx = pool.begin().await?;
        let ids: Vec<_> = page.changes.iter().map(|e| e.entity_id).collect();
        let mut tracked: HashSet<Uuid> = sqlx::query_scalar::<_, Uuid>(
            "SELECT DISTINCT entity_id FROM metadata_item WHERE entity_id=ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        if integrated && !ids.is_empty() {
            editions.invalidate();
            tracked.extend(sqlx::query_scalar::<_, Uuid>(
                "SELECT DISTINCT entity_id FROM metadata_replacement WHERE entity_id=ANY($1)",
            ).bind(&ids).fetch_all(&mut *tx).await?);
            hierarchy::changed_sources(&mut tx, &ids).await?;
        }
        for change in page.changes {
            if tracked.contains(&change.entity_id) {
                snapshots::change(&mut tx, &change, integrated).await?;
                // Preserve the order of chains of redirects and deletes.
                if let Some(target) = change.target {
                    tracked.insert(target);
                }
                count += 1;
            }
        }
        sqlx::query(
            "UPDATE metadata_sync SET catalog_after=$1,
            next_poll=CASE WHEN $2 THEN now()+make_interval(secs=>600+random()*300) ELSE now() END",
        )
        .bind(page.next)
        .bind(page.next == page.head)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if page.next == page.head {
            break;
        }
        c.after = Some(page.next);
    }
    Ok(count)
}

pub async fn tick(
    pool: &PgPool,
    client: &Client,
    origin: &str,
    force: bool,
    editions: &mut hierarchy::EditionCache,
) -> Result<Report> {
    let lock = PgAdvisoryLock::new("heya:metadata:consumer");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(Report {
            busy: true,
            ..Default::default()
        });
    };
    let origin = origin.trim_end_matches('/');
    let saved: Option<String> = sqlx::query_scalar("SELECT origin FROM metadata_sync")
        .fetch_one(pool)
        .await?;
    ensure!(
        saved.as_deref().is_none_or(|s| s == origin),
        "database already bound to another metadata server"
    );
    // Process saved receipts before new submissions. A transient failure in one
    // lane must not prevent an unrelated cached refresh or completion.
    if saved.is_none() {
        // Validate the configured root and installation before pinning it.
        client
            .changes(&Cursor {
                limit: Some(1),
                ..Default::default()
            })
            .await?;
        sqlx::query("UPDATE metadata_sync SET origin=$1")
            .bind(origin)
            .execute(pool)
            .await?;
    }
    let integrated = recovery::integrated(pool).await?;
    let completed = completions(pool, client, integrated).await;
    let submitted = if completed.is_ok() {
        items::submit(pool, client, integrated).await
    } else {
        Ok(0)
    };
    let changes = changes(pool, client, force, integrated, editions).await;
    let reads = snapshots::refresh(pool, client, integrated).await;
    let (hierarchy, display_links) = tokio::join!(
        hierarchy::tick(pool, client, editions, integrated),
        display_links::tick(pool, client),
    );
    Ok(Report {
        busy: false,
        submitted: submitted?,
        completed: completed?,
        changes: changes?,
        reads: reads?,
        hierarchy: hierarchy?,
        display_links: display_links?,
    })
}

pub async fn consume(pool: &PgPool) -> Result<()> {
    let Ok(token) = std::env::var("HEYA_METADATA_TOKEN") else {
        return std::future::pending().await;
    };
    let origin =
        std::env::var("HEYA_METADATA_URL").unwrap_or_else(|_| "http://127.0.0.1:3071".into());
    let client = Client::new(&origin, &token)?;
    let mut startup = true;
    let mut delay = 2;
    let mut editions = hierarchy::EditionCache::default();
    loop {
        match tick(pool, &client, &origin, startup, &mut editions).await {
            Ok(report) => {
                if !report.busy {
                    startup = false;
                    let active =
                        report.submitted + report.completed + report.changes + report.reads > 0
                            || report.hierarchy.scopes > 0
                            || report.display_links > 0;
                    // Idle workers publish liveness at most once per minute.
                    let _ = sqlx::query(
                        "UPDATE metadata_sync SET last_sync_at=now(),
                        last_activity_at=CASE WHEN $1 THEN now() ELSE last_activity_at END,
                        last_activity=CASE WHEN $1 THEN $2 ELSE last_activity END
                        WHERE $1 OR last_sync_at IS NULL OR last_sync_at < now()-interval '1 minute'
                            OR last_error_at>last_sync_at",
                    )
                    .bind(active)
                    .bind(sqlx::types::Json(&report))
                    .execute(pool)
                    .await;
                }
                delay = 2;
            }
            Err(err) => {
                let _ = sqlx::query("UPDATE metadata_sync SET last_error_at=now()")
                    .execute(pool)
                    .await;
                tracing::warn!(error=%err,"metadata sync deferred");
                delay = (delay * 2).min(300);
            }
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}
