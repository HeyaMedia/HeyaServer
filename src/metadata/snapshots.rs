//! Both feeds schedule reads here. Only the local consumer writes snapshots.
//! An HTTP request never spans a database transaction.
use super::{Tx, display_links, hierarchy, items, recovery};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use heya_metadata_client::{
    Client, Error, Pending, Read, Uuid,
    api::{Batch, Change, Edition, Known},
};
use sqlx::{PgPool, QueryBuilder, types::Json};

pub(super) async fn stage(
    tx: &mut Tx<'_>, local: &str, intent: Uuid, id: Uuid, lang: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO metadata_replacement(local_id,intent,entity_id,language) VALUES ($1,$2,$3,$4)
         ON CONFLICT(local_id) DO UPDATE SET intent=$2,entity_id=$3,language=$4",
    )
    .bind(local)
    .bind(intent)
    .bind(id)
    .bind(lang)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn activate(tx: &mut Tx<'_>, id: Uuid, language: &str) -> Result<()> {
    // The replacement and the first usable snapshot become visible together.
    let prior: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT m.entity_id,m.language FROM metadata_item m
         JOIN metadata_replacement r USING(local_id,intent)
         WHERE r.entity_id=$1 AND r.language=$2 AND m.entity_id IS NOT NULL AND m.state='ready'",
    ).bind(id).bind(language).fetch_all(&mut **tx).await?;
    let locals: Vec<String> = sqlx::query_scalar(
        "WITH switched AS (
           UPDATE metadata_item m SET entity_id=$1,language=$2 FROM metadata_replacement r
           WHERE r.local_id=m.local_id AND r.intent=m.intent AND m.state='ready'
             AND r.entity_id=$1 AND r.language=$2
           RETURNING m.local_id
         ) DELETE FROM metadata_replacement r USING switched s
           WHERE r.local_id=s.local_id RETURNING r.local_id",
    )
    .bind(id)
    .bind(language)
    .fetch_all(&mut **tx)
    .await?;
    for local in locals {
        hierarchy::matched(tx, &local).await?;
    }
    for (old, lang) in prior {
        sqlx::query(
            "DELETE FROM metadata_snapshot WHERE entity_id=$1 AND language=$2
               AND NOT EXISTS(SELECT FROM metadata_item WHERE entity_id=$1 AND language=$2)
               AND NOT EXISTS(SELECT FROM metadata_replacement WHERE entity_id=$1 AND language=$2)",
        ).bind(old).bind(lang).execute(&mut **tx).await?;
    }
    Ok(())
}

pub async fn schedule(tx: &mut Tx<'_>, id: Uuid, lang: &str, reset: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO metadata_snapshot(entity_id,language,reset_revision) VALUES ($1,$2,$3)
        ON CONFLICT(entity_id,language) DO UPDATE SET wanted=true,
        due=CASE WHEN metadata_snapshot.wanted THEN metadata_snapshot.due ELSE now() END,
        attempts=CASE WHEN metadata_snapshot.wanted THEN metadata_snapshot.attempts ELSE 0 END,
        error_code=CASE WHEN metadata_snapshot.wanted THEN metadata_snapshot.error_code END,
        reset_revision=metadata_snapshot.reset_revision OR excluded.reset_revision
        WHERE excluded.reset_revision OR NOT metadata_snapshot.wanted",
    )
    .bind(id)
    .bind(lang)
    .bind(reset)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn retire(tx: &mut Tx<'_>, id: Uuid, target: Option<Uuid>, reset: bool, integrated: bool) -> Result<()> {
    ensure!(Some(id) != target, "self redirect");
    if integrated {
        if let Some(target) = target {
            let languages: Vec<String> = sqlx::query_scalar(
                "WITH redirected AS (
                    UPDATE metadata_replacement SET entity_id=$2 WHERE entity_id=$1 RETURNING language
                 ), staged AS (
                    INSERT INTO metadata_replacement(local_id,intent,entity_id,language)
                    SELECT m.local_id,m.intent,$2,m.language FROM metadata_item m
                    JOIN metadata_snapshot s USING(entity_id,language)
                    WHERE m.entity_id=$1 AND m.state='ready' AND s.edition IS NOT NULL
                    ON CONFLICT DO NOTHING RETURNING language
                 ) SELECT language FROM redirected UNION SELECT language FROM staged",
            )
            .bind(id).bind(target).fetch_all(&mut **tx).await?;
            sqlx::query(
                "UPDATE metadata_snapshot SET wanted=false,pending_request=NULL
                 WHERE entity_id=$1 AND wanted",
            ).bind(id).execute(&mut **tx).await?;
            for language in languages.into_iter().collect::<std::collections::BTreeSet<_>>() {
                schedule(tx, target, &language, reset).await?;
            }
        } else {
            sqlx::query(
                "WITH removed AS (
                    DELETE FROM metadata_replacement WHERE entity_id=$1 RETURNING local_id,intent
                 ) UPDATE metadata_item m SET state='failed',error_code='replacement_deleted'
                    FROM removed r WHERE m.local_id=r.local_id AND m.intent=r.intent",
            ).bind(id).execute(&mut **tx).await?;
        }
    }
    if let Some(target) = target {
        let update = if integrated {
            "UPDATE metadata_item m SET entity_id=$2 WHERE entity_id=$1
             AND NOT EXISTS(SELECT FROM metadata_replacement WHERE local_id=m.local_id)
             RETURNING language"
        } else {
            "UPDATE metadata_item SET entity_id=$2 WHERE entity_id=$1 RETURNING language"
        };
        let locales: Vec<String> = sqlx::query_scalar(update)
        .bind(id)
        .bind(target)
        .fetch_all(&mut **tx)
        .await?;
        for lang in locales
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        {
            schedule(tx, target, &lang, reset).await?;
        }
    } else {
        sqlx::query(
            "UPDATE metadata_item SET entity_id=NULL,language=NULL,
            state=CASE WHEN state='ready' THEN 'deleted' ELSE state END WHERE entity_id=$1",
        )
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("DELETE FROM metadata_snapshot WHERE entity_id=$1
                 AND NOT EXISTS(SELECT FROM metadata_item WHERE entity_id=$1)")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn change(tx: &mut Tx<'_>, c: &Change, integrated: bool) -> Result<()> {
    match c.action.as_str() {
        "upsert" => {
            // A fallback may be superseded even by revision 1 of a new language.
            sqlx::query(
                "UPDATE metadata_snapshot SET wanted=true,
                due=CASE WHEN wanted THEN due ELSE now() END,pending_request=NULL,
                attempts=CASE WHEN wanted THEN attempts ELSE 0 END,error_code=NULL
                WHERE entity_id=$1 AND (language=$2 OR actual_language IS DISTINCT FROM language)
                AND (actual_language IS DISTINCT FROM $2 OR revision<$3)",
            )
            .bind(c.entity_id)
            .bind(&c.language)
            .bind(c.revision)
            .execute(&mut **tx)
            .await?;
        }
        "redirect" => {
            retire(
                tx,
                c.entity_id,
                Some(c.target.context("missing redirect")?),
                false,
                integrated,
            )
            .await?
        }
        "delete" => retire(tx, c.entity_id, None, false, integrated).await?,
        _ => bail!("unknown catalogue change"),
    }
    Ok(())
}

// The caller captured a head before starting. Page through *local* bindings,
// so a reset never requires downloading the whole shared catalogue.
pub(super) async fn resume(pool: &PgPool, client: &Client) -> Result<bool> {
    let reset: Option<bool> = sqlx::query_scalar(
        "SELECT reset_revision FROM metadata_recovery WHERE stream_id IS NOT NULL",
    ).fetch_optional(pool).await?;
    let Some(reset) = reset else { return Ok(false) };
    reconcile(pool, client, reset, true).await?;
    Ok(true)
}

pub async fn reconcile(pool: &PgPool, client: &Client, reset: bool, integrated: bool) -> Result<()> {
    let mut last: Option<(Uuid, String)> = if integrated {
        sqlx::query_as(
            "SELECT after_id,after_language FROM metadata_recovery WHERE after_id IS NOT NULL",
        ).fetch_optional(pool).await?
    } else {
        None
    };
    loop {
        let rows: Vec<Snapshot> = sqlx::query_as(
            "SELECT entity_id,language,actual_language,revision,etag,reset_revision,pending_request,attempts
            FROM metadata_snapshot WHERE ($1::uuid IS NULL OR (entity_id,language)>($1,$2))
            ORDER BY entity_id,language LIMIT 100",
        )
        .bind(last.as_ref().map(|(id, _): &(Uuid, String)| id))
        .bind(last.as_ref().map(|(_, lang)| lang))
        .fetch_all(pool)
        .await?;
        let Some(end) = rows.last() else {
            if integrated {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "UPDATE metadata_sync SET catalog_id=r.stream_id,catalog_after=r.head,next_poll=now()
                     FROM metadata_recovery r WHERE r.stream_id IS NOT NULL",
                ).execute(&mut *tx).await?;
                sqlx::query(
                    "UPDATE metadata_recovery SET stream_id=NULL,head=NULL,after_id=NULL,after_language=NULL",
                ).execute(&mut *tx).await?;
                tx.commit().await?;
            }
            break;
        };
        last = Some((end.entity_id, end.language.clone()));
        for lang in rows
            .iter()
            .map(|s| s.language.as_str())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let items: Vec<_> = rows
                .iter()
                .filter(|s| s.language == lang)
                .map(|s| Known {
                    id: s.entity_id,
                    language: s.actual_language.clone(),
                    revision: s.revision,
                })
                .collect();
            if items.is_empty() {
                continue;
            }
            let batch = Batch {
                language: Some(lang.to_owned()),
                items,
            };
            let statuses = client.batch(&batch).await?;
            ensure!(statuses.len() == batch.items.len(), "incomplete batch");
            let mut tx = pool.begin().await?;
            for (s, k) in statuses.into_iter().zip(&batch.items) {
                ensure!(s.id == k.id, "invalid batch order");
                match s.state.as_str() {
                    "unchanged" if !reset => {}
                    // A restore can reuse a revision number with different data.
                    "changed" | "unchanged" => schedule(&mut tx, k.id, lang, reset).await?,
                    "redirect" => {
                        retire(
                            &mut tx,
                            k.id,
                            Some(s.target.context("missing redirect")?),
                            reset,
                            integrated,
                        )
                        .await?
                    }
                    "deleted" => retire(&mut tx, k.id, None, reset, integrated).await?,
                    "unknown" => {
                        sqlx::query(
                            "UPDATE metadata_snapshot SET error_code='unknown',wanted=false,pending_request=NULL,
                            reset_revision=true WHERE entity_id=$1 AND language=$2 AND pending_request IS NULL",
                        )
                        .bind(k.id)
                        .bind(lang)
                        .execute(&mut *tx)
                        .await?;
                    }
                    _ => bail!("unknown batch status"),
                }
            }
            tx.commit().await?;
        }
        if integrated {
            sqlx::query(
                "UPDATE metadata_recovery SET after_id=$1,after_language=$2",
            ).bind(end.entity_id).bind(&end.language).execute(pool).await?;
            break;
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Snapshot {
    entity_id: Uuid,
    language: String,
    actual_language: Option<String>,
    revision: Option<i64>,
    etag: Option<String>,
    reset_revision: bool,
    pending_request: Option<Uuid>,
    attempts: i32,
    #[sqlx(default)]
    receipt_polls: i32,
}

enum FetchError {
    Service(Error),
    Terminal(&'static str),
    Provider(String),
}

// A 202 is a receipt, not an invitation to dispatch another catalogue read.
// A status check survives restarts and never submits new provider work.
async fn fetch(client: &Client, s: &Snapshot) -> Result<Read<Edition>, FetchError> {
    if let Some(id) = s.pending_request {
        match client.status(id).await {
            Ok(status) => match status.state.as_str() {
                "queued" | "running" => {
                    return Ok(Read::Pending(Pending {
                        id,
                        retry_after: std::time::Duration::from_secs(2),
                    }));
                }
                "missing" => return Err(FetchError::Terminal("missing")),
                "failed" => return Err(FetchError::Provider(
                    status.error_code.unwrap_or_else(|| "request_failed".into()),
                )),
                "ready" if status.entity_id.is_none_or(|id| id == s.entity_id) => {}
                _ => return Err(FetchError::Service(Error::Protocol)),
            },
            Err(Error::Service {
                status: 404 | 410, ..
            }) => return Err(FetchError::Provider("request_expired".into())),
            Err(error) => return Err(FetchError::Service(error)),
        }
    }
    let tag = s.etag.as_deref().filter(|_| !s.reset_revision);
    let result = client
        .record(s.entity_id, Some(&s.language), tag)
        .await
        .map_err(FetchError::Service)?;
    match &result {
        Read::Found { value, .. } if value.record.id != s.entity_id || value.revision <= 0
            || value.record.language.is_empty() => return Err(FetchError::Terminal("invalid_response")),
        Read::Found { value, .. } if !s.reset_revision
            && ((s.actual_language.as_deref() == Some(&value.record.language)
                 && s.revision.is_some_and(|r| r > value.revision))
                || (s.actual_language.as_ref() == Some(&s.language) && value.record.language != s.language))
            => return Err(FetchError::Terminal("stale_revision")),
        Read::Unchanged { .. } if tag.is_none() => return Err(FetchError::Terminal("invalid_response")),
        Read::Redirect(id) if *id == s.entity_id || id.is_nil() => {
            return Err(FetchError::Terminal("invalid_redirect"));
        }
        _ => {}
    }
    Ok(result)
}

async fn failed(
    pool: &PgPool, s: &Snapshot, code: &str, temporary: bool, keep_receipt: bool,
) -> Result<()> {
    let retry = temporary && s.attempts < recovery::RETRIES;
    let reason = if temporary && !retry {
        format!("retry_exhausted_{code}")
    } else {
        code.to_owned()
    };
    sqlx::query(
        "UPDATE metadata_snapshot SET wanted=$3,error_code=$4,attempts=attempts+1,
            pending_request=CASE WHEN $3 AND $5 THEN pending_request END,
            due=now()+make_interval(secs=>greatest(
                CASE WHEN $4='rate_limited' THEN 300 ELSE 0 END,30*(1<<least(attempts,6))))
         WHERE entity_id=$1 AND language=$2 AND wanted AND pending_request IS NOT DISTINCT FROM $6",
    ).bind(s.entity_id).bind(&s.language).bind(retry).bind(reason)
        .bind(keep_receipt).bind(s.pending_request).execute(pool).await?;
    Ok(())
}

pub async fn refresh(pool: &PgPool, client: &Client, integrated: bool) -> Result<usize> {
    let bindings = if integrated { "metadata_target" } else { "metadata_item" };
    let polls = if integrated { "receipt_polls" } else { "attempts" };
    let rows: Vec<Snapshot> = QueryBuilder::new(
        "SELECT entity_id,language,actual_language,revision,etag,reset_revision,pending_request,attempts,",
    )
    .push(polls)
    .push(
        " AS receipt_polls
        FROM metadata_snapshot s WHERE wanted AND due<=now()
        AND (pending_request IS NOT NULL OR NOT EXISTS(
            SELECT FROM metadata_snapshot WHERE wanted AND error_code IN ('queue_full','rate_limited') AND due>now()))
        AND EXISTS(SELECT FROM ",
    )
    .push(bindings)
    .push(
        " m LEFT JOIN media_item i ON i.id::text=m.local_id LEFT JOIN library l ON l.id=i.library_id
        WHERE m.entity_id=s.entity_id AND m.language=s.language AND (i.id IS NULL OR (i.available AND l.enrich)))
        ORDER BY due,entity_id,language LIMIT 50",
    )
    .build_query_as()
    .fetch_all(pool)
    .await?;
    let mut count = 0;
    // Overlap a small window of HTTP reads. Apply them in queue order,
    // keeping redirects and database writes on the single consumer.
    let responses = stream::iter(rows)
        .map(|s| async move {
            let result = fetch(client, &s).await;
            (s, result)
        })
        .buffered(3);
    tokio::pin!(responses);
    while let Some((s, result)) = responses.next().await {
        count += 1;
        let id = s.entity_id;
        let lang = &s.language;
        match result {
            Ok(Read::Pending(_)) if s.receipt_polls >= 12 => {
                failed(pool, &s, "receipt_timeout", false, false).await?;
            }
            Ok(Read::Pending(receipt)) => {
                // Leave the last good revision intact while the shared request runs.
                QueryBuilder::new("UPDATE metadata_snapshot SET pending_request=$4,")
                    .push(polls)
                    .push("=")
                    .push(polls)
                    .push(
                        "+1, due=now()+make_interval(secs=>greatest(
                            $3::double precision,least(300,2*(1<<least(",
                    )
                    .push(polls)
                    .push(
                        ",8))))), error_code=NULL
                         WHERE entity_id=$1 AND language=$2 AND wanted",
                    )
                    .build()
                    .bind(id)
                    .bind(lang)
                    .bind(receipt.retry_after.as_secs_f64())
                    .bind(receipt.id)
                    .execute(pool)
                    .await?;
            }
            Ok(Read::Found { value, etag, .. }) => {
                let conflict: bool = QueryBuilder::new("SELECT EXISTS(SELECT FROM ")
                    .push(bindings)
                    .push(
                        " b JOIN metadata_item m USING(local_id)
                       WHERE b.entity_id=$1 AND b.language=$2 AND m.state='ready' AND
                         (m.payload#>>'{evidence,kind}' <> $3::jsonb#>>'{detail,kind}'
                          OR EXISTS(SELECT FROM jsonb_each_text(m.payload#>'{evidence,ids}') claim
                             WHERE $3::jsonb->'ids' ? claim.key
                               AND $3::jsonb->'ids'->>claim.key <> claim.value)))",
                    )
                    .build_query_scalar()
                    .bind(id)
                    .bind(lang)
                    .bind(Json(&value.record))
                    .fetch_one(pool)
                    .await?;
                if conflict {
                    failed(pool, &s, "identity_conflict", false, false).await?;
                    continue;
                }
                let newer = s.reset_revision
                    || s.actual_language.as_ref() != Some(&value.record.language)
                    || s.revision.is_none_or(|r| r < value.revision);
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "UPDATE metadata_snapshot SET
                    actual_language=CASE WHEN $3 THEN $4 ELSE actual_language END,
                    revision=CASE WHEN $3 THEN $5 ELSE revision END,
                    edition=CASE WHEN $3 THEN $6 ELSE edition END,
                    etag=CASE WHEN $3 THEN $7 ELSE etag END,
                    wanted=false,reset_revision=false,error_code=NULL,attempts=0,pending_request=NULL,checked_at=now()
                    WHERE entity_id=$1 AND language=$2",
                )
                .bind(id)
                .bind(lang)
                .bind(newer)
                .bind(&value.record.language)
                .bind(value.revision)
                .bind(Json(&value))
                .bind(etag)
                .execute(&mut *tx)
                .await?;
                if integrated {
                    activate(&mut tx, id, lang).await?;
                }
                if newer {
                    hierarchy::published(&mut tx, id, lang).await?;
                    display_links::published(
                        &mut tx,
                        id,
                        lang,
                        &value.record.language,
                        value.revision,
                    )
                    .await?;
                }
                tx.commit().await?;
            }
            Ok(Read::Unchanged { .. }) => {
                let mut tx = pool.begin().await?;
                sqlx::query(
                    "UPDATE metadata_snapshot SET wanted=false,error_code=NULL,attempts=0,pending_request=NULL,checked_at=now()
                    WHERE entity_id=$1 AND language=$2",
                )
                .bind(id)
                .bind(lang)
                .execute(&mut *tx)
                .await?;
                if integrated {
                    activate(&mut tx, id, lang).await?;
                }
                tx.commit().await?;
            }
            response @ (Ok(Read::Redirect(_))
            | Err(FetchError::Service(Error::Service { status: 410, .. }))) => {
                let target = if let Ok(Read::Redirect(target)) = response {
                    Some(target)
                } else {
                    None
                };
                let mut tx = pool.begin().await?;
                retire(&mut tx, id, target, s.reset_revision, integrated).await?;
                tx.commit().await?
            }
            Err(FetchError::Terminal(code)) => {
                failed(pool, &s, code, false, false).await?;
            }
            Err(FetchError::Provider(code)) => {
                failed(pool, &s, &code, recovery::temporary(&code), false).await?;
            }
            Err(FetchError::Service(err)) => {
                failed(pool, &s, items::code(&err), items::transient(&err), true).await?;
                if items::transient(&err) {
                    break;
                }
            }
        }
    }
    Ok(count)
}

/// Revalidate a known binding via the conditional record endpoint. Keep
/// pending receipts, local edits, ETags, and any in-progress backoff intact.
pub enum Recheck {
    Item(Uuid),
    Library(Uuid),
    Scheduled,
}

pub async fn recheck(conn: &mut sqlx::PgConnection, scope: Recheck) -> sqlx::Result<i64> {
    let (library, item, scheduled) = match scope {
        Recheck::Library(id) => (Some(id), None, false),
        Recheck::Item(id) => (None, Some(id), false),
        Recheck::Scheduled => (None, None, true),
    };
    // Two libraries can share the same entity and locale. Lock each snapshot
    // once. Scheduled runs skip parked errors and never refill an active job.
    let integrated: bool = sqlx::query_scalar("SELECT to_regclass('metadata_recovery') IS NOT NULL")
        .fetch_one(&mut *conn).await?;
    let bindings = if integrated { "metadata_target" } else { "metadata_item" };
    let queued = QueryBuilder::new(
        "WITH candidates AS (
        SELECT s.entity_id,s.language FROM metadata_snapshot s
        WHERE NOT s.wanted AND (NOT $3 OR (s.error_code IS NULL
          AND (s.checked_at IS NULL OR s.checked_at<now()-interval '7 days')))
        AND EXISTS (SELECT FROM ",
    )
    .push(bindings)
    .push(
        " m JOIN media_item i ON i.id::text=m.local_id
          JOIN library l ON l.id=i.library_id
          WHERE m.entity_id=s.entity_id AND m.language=s.language AND m.state='ready'
          AND i.available AND l.enrich AND (NOT $3 OR l.refresh_metadata)
          AND ($1::uuid IS NULL OR i.library_id=$1) AND ($2::uuid IS NULL OR i.id=$2))
        ORDER BY s.checked_at NULLS FIRST,s.entity_id,s.language
        LIMIT CASE WHEN $3 THEN 500 END FOR UPDATE SKIP LOCKED)
        UPDATE metadata_snapshot s SET wanted=true,due=now(),attempts=0,error_code=NULL,pending_request=NULL
        FROM candidates c WHERE s.entity_id=c.entity_id AND s.language=c.language",
    )
    .build()
    .bind(library)
    .bind(item)
    .bind(scheduled)
    .execute(conn)
    .await?;
    Ok(queued.rows_affected() as i64)
}
