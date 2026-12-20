//! Durable recovery is dormant on the baseline schema. The consumer already
//! holds the metadata advisory lock, including during private receipt repair.
use super::{items, Tx};
use anyhow::Result;
use heya_metadata_client::{Client, Error, Uuid, api::LookupState};
use sqlx::PgPool;

pub(crate) async fn integrated(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('metadata_recovery') IS NOT NULL")
        .fetch_one(pool)
        .await
}

pub(super) const RETRIES: i32 = 3;

pub(super) fn temporary(code: &str) -> bool {
    matches!(code, "expired" | "request_expired" | "rate_limited" | "upstream_unavailable"
        | "service_unavailable" | "queue_full" | "timeout")
}

// Terminal outcomes are immutable in the private lookup service. Only a
// definitive failure or a missing receipt warrants a new idempotency key.
pub(super) async fn requeue(pool: &PgPool, limit: i64) -> Result<()> {
    sqlx::query(
        "WITH retry AS MATERIALIZED (
            SELECT m.local_id,gen_random_uuid() AS key
            FROM metadata_item m
            LEFT JOIN media_item i ON i.id::text=m.local_id
            LEFT JOIN library l ON l.id=i.library_id
            WHERE m.state='failed' AND m.due<=now() AND m.attempts<$2
              AND m.error_code=ANY($3)
              AND (i.id IS NULL OR (i.available AND l.enrich))
              AND m.payload#>>'{evidence,kind}'=ANY($4)
            ORDER BY m.due,m.intent LIMIT $1 FOR UPDATE OF m SKIP LOCKED
        ) UPDATE metadata_item m SET intent=r.key,
            payload=jsonb_set(m.payload,'{key}',to_jsonb(r.key)),state='queued',
            request_id=NULL,outcome=NULL,attempts=m.attempts+1,
            due=now()+make_interval(secs=>greatest(
                CASE m.attempts WHEN 0 THEN 60 WHEN 1 THEN 300 ELSE 900 END,
                CASE WHEN m.error_code='rate_limited' THEN 300 ELSE 0 END))
          FROM retry r WHERE m.local_id=r.local_id",
    )
    .bind(limit)
    .bind(RETRIES)
    .bind(&["expired", "request_expired", "rate_limited", "upstream_unavailable",
        "service_unavailable", "queue_full", "timeout"][..])
    .bind(&heya_metadata_client::api::KINDS[..])
    .execute(pool)
    .await?;
    Ok(())
}

// Lost submissions use the same key. A status failure keeps the same receipt.
// Neither a successful POST nor an ordinary feed poll refills the budget.
pub(super) async fn failure(
    pool: &PgPool,
    intents: &[Uuid],
    receipt: Option<Uuid>,
    err: &Error,
) -> Result<()> {
    sqlx::query(
        "UPDATE metadata_item SET
          state=CASE WHEN $3 AND attempts<$5 THEN state ELSE 'failed' END,
          error_code=CASE WHEN $3 AND attempts>=$5 THEN 'retry_exhausted_'||$4 ELSE $4 END,
          attempts=attempts+CASE WHEN $3 AND attempts<$5 THEN 1 ELSE 0 END,
          due=now()+make_interval(secs=>greatest(
              CASE attempts WHEN 0 THEN 15 WHEN 1 THEN 60 ELSE 300 END,
              CASE WHEN $4='rate_limited' THEN 300 ELSE 0 END))
         WHERE (state='queued' AND intent=ANY($1))
            OR (state='pending' AND request_id=$2)",
    )
    .bind(intents)
    .bind(receipt)
    .bind(items::transient(err))
    .bind(items::code(err))
    .bind(RETRIES)
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn mark_receipts(tx: &mut Tx<'_>) -> Result<()> {
    // Do not advance a 202's Retry-After deadline during a cursor reset.
    sqlx::query("UPDATE metadata_item SET error_code='receipt_unchecked' WHERE state='pending'")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(super) async fn receipts(pool: &PgPool, client: &Client, integrated: bool) -> Result<usize> {
    // A feed can miss an event if submission succeeded before a crash and a
    // new cursor was taken before the POST replay. Probe only overdue receipts
    // or those explicitly marked by reset, in short, restartable batches.
    let ids: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT request_id, bool_and(due<now()-interval '30 minutes')
         FROM metadata_item WHERE state='pending' AND due<=now() AND request_id IS NOT NULL
           AND (error_code IS NOT NULL OR due<now()-interval '30 minutes')
         GROUP BY request_id ORDER BY min(due),request_id LIMIT 8",
    )
    .fetch_all(pool)
    .await?;
    let mut count = 0;
    for (id, overdue) in ids {
        match client.lookup_status(id).await {
            Ok(result) if result.request_id != id => {
                failure(pool, &[], Some(id), &Error::Protocol).await?;
            }
            Ok(result) if matches!(result.state, LookupState::Pending) => {
                sqlx::query(
                    "UPDATE metadata_item SET
                       state=CASE WHEN $2 THEN 'failed' ELSE state END,
                       error_code=CASE WHEN $2 THEN 'receipt_timeout' END,
                       due=now()+interval '2 seconds'
                     WHERE request_id=$1 AND state='pending'",
                )
                .bind(id)
                .bind(overdue)
                .execute(pool)
                .await?;
            }
            Ok(result) => {
                let mut tx = pool.begin().await?;
                count += items::apply(&mut tx, &[], &result, integrated).await?;
                tx.commit().await?;
            }
            Err(Error::Service { status: 404 | 410, .. }) => {
                sqlx::query(
                    "UPDATE metadata_item SET state='failed',due=now(),
                       error_code=CASE WHEN attempts>=$2 THEN 'retry_exhausted_request_expired'
                                       ELSE 'request_expired' END
                     WHERE request_id=$1 AND state='pending'",
                )
                .bind(id)
                .bind(RETRIES)
                .execute(pool)
                .await?;
            }
            Err(err) => {
                failure(pool, &[], Some(id), &err).await?;
                if items::transient(&err) {
                    break;
                }
            }
        }
    }
    Ok(count)
}
