//! The local item ID and edits never cross the service boundary.
use super::{Tx, hierarchy, recovery, snapshots};
use anyhow::{Context, Result, ensure};
use heya_metadata_client::{
    Client, Error, Read, Submission, Uuid,
    api::{Claims, Detail, Discovery, Lookup, LookupResult, LookupState},
};
use serde_json::Value;
use sqlx::{PgPool, types::Json};

/// Keep offline scan intents in the same transaction as the local catalog.
pub async fn enqueue_library(
    conn: &mut sqlx::PgConnection,
    items: Vec<(Uuid, Discovery)>,
) -> Result<()> {
    for batch in items.chunks(500) {
        let payloads = batch
            .iter()
            .filter(|(_, evidence)| heya_metadata_client::api::KINDS.contains(&evidence.kind.as_str()))
            .map(|(id, evidence)| {
                let lookup = Lookup {
                    key: Uuid::new_v4(),
                    evidence: evidence.clone(),
                    sections: vec![],
                    candidate: None,
                    entity_id: None,
                };
                serde_json::json!({"id":id,"payload":lookup})
            })
            .collect::<Vec<_>>();
        // A rescan can preserve the local artist ID after correcting a guest
        // credit. Do not keep showing the guest's snapshot during the new lookup.
        sqlx::query("INSERT INTO metadata_item(local_id,intent,original,payload,state)
            SELECT id,(payload->>'key')::uuid,payload-'key',payload,'queued'
            FROM jsonb_to_recordset($1) AS r(id text,payload jsonb)
            ON CONFLICT(local_id) DO UPDATE SET intent=excluded.intent,original=excluded.original,
            (entity_id,language)=(SELECT metadata_item.entity_id,metadata_item.language
                WHERE excluded.original#>>'{evidence,kind}' <> 'artist'
                   OR metadata_item.original#>>'{evidence,ids,musicbrainz}' IS NULL
                   OR metadata_item.original#>>'{evidence,ids,musicbrainz}'
                       = excluded.original#>>'{evidence,ids,musicbrainz}'),
            payload=excluded.payload,state='queued',request_id=NULL,outcome=NULL,error_code=NULL,attempts=0,identity_rechecks=0,due=now()
            WHERE metadata_item.original IS DISTINCT FROM excluded.original
              AND (metadata_item.payload-'key') IS DISTINCT FROM excluded.original
              AND NOT (metadata_item.payload ? 'candidate' OR metadata_item.payload ? 'entity_id')")
            .bind(Json(payloads)).execute(&mut *conn).await?;
    }
    Ok(())
}

pub async fn enqueue(
    pool: &PgPool,
    item: &str,
    mut evidence: Discovery,
    mut sections: Vec<String>,
    retry: bool,
) -> Result<()> {
    ensure!(
        (1..=512).contains(&item.chars().count()),
        "invalid local item ID"
    );
    ensure!(
        heya_metadata_client::api::KINDS.contains(&evidence.kind.as_str()),
        "unsupported metadata kind"
    );
    evidence.language = Some(
        heya_metadata_client::api::locale(evidence.language.as_deref())
            .context("unsupported language")?
            .into(),
    );
    sections.sort_unstable();
    sections.dedup();
    let input = Lookup {
        key: Uuid::new_v4(),
        evidence,
        sections,
        candidate: None,
        entity_id: None,
    };
    // For library items, original is the scanner's evidence. Keep it when
    // the operator supplies a corrected identity so a routine rescan cannot
    // replace their choice. A changed file can still trigger a fresh match.
    sqlx::query(
        "INSERT INTO metadata_item(local_id,intent,original,payload,state)
        VALUES ($1,$2,$3::jsonb-'key',$3,'queued')
        ON CONFLICT(local_id) DO UPDATE SET intent=$2,
          original=CASE WHEN EXISTS (SELECT FROM media_item WHERE id::text=$1)
                        THEN metadata_item.original ELSE excluded.original END,
          payload=$3,state='queued',request_id=NULL,outcome=NULL,error_code=NULL,attempts=0,identity_rechecks=0,due=now()
        WHERE ($4 AND metadata_item.state NOT IN ('queued','pending'))
           OR (metadata_item.original IS DISTINCT FROM excluded.original
             AND (metadata_item.payload-'key') IS DISTINCT FROM excluded.original
             AND NOT (metadata_item.payload ? 'candidate' OR metadata_item.payload ? 'entity_id'))",
    )
    .bind(item)
    .bind(input.key)
    .bind(Json(input))
    .bind(retry)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn select(pool: &PgPool, item: &str, choice: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    ensure!(
        select_in(&mut tx, item, choice).await?,
        "not a pending choice for this item"
    );
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn select_in(tx: &mut Tx<'_>, item: &str, choice: Uuid) -> sqlx::Result<bool> {
    let Some((Json(mut input),Json(outcome)))=sqlx::query_as::<_,(Json<Lookup>,Json<LookupResult>)>(
        "SELECT payload,outcome FROM metadata_item WHERE local_id=$1 AND state='needs_selection' FOR UPDATE")
        .bind(item).fetch_optional(&mut **tx).await? else {return Ok(false);};
    let Some(hit) = outcome
        .candidates
        .into_iter()
        .find(|c| !choice.is_nil() && c.kind == input.evidence.kind
            && c.candidate.or(c.id) == Some(choice))
    else {
        return Ok(false);
    };
    input.key = Uuid::new_v4();
    input.evidence = Discovery {
        kind: hit.kind,
        language: input.evidence.language,
        ..Default::default()
    };
    input.candidate = hit.candidate;
    input.entity_id = hit.id.filter(|_| input.candidate.is_none());
    sqlx::query(
        "UPDATE metadata_item SET intent=$2,payload=$3,state='queued',request_id=NULL,
        outcome=NULL,error_code=NULL,attempts=0,identity_rechecks=0,due=now() WHERE local_id=$1",
    )
    .bind(item)
    .bind(input.key)
    .bind(Json(input))
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

pub async fn cached(pool: &PgPool, item: &str) -> Result<Value> {
    sqlx::query_scalar("SELECT jsonb_build_object(
        'local_id',local_id,'intent',intent,'state',state,'request_id',request_id,'outcome',outcome,
        'attempts',i.attempts,'due',CASE WHEN state IN ('queued','pending') THEN i.due END,
        'entity_id',i.entity_id,'language',i.language,'error_code',i.error_code,'local_edits',local_edits,
        'refresh_pending',coalesce(s.wanted,false),'refresh_error',s.error_code,'snapshot',s.edition)
        FROM metadata_item i LEFT JOIN metadata_snapshot s USING(entity_id,language) WHERE local_id=$1")
        .bind(item).fetch_optional(pool).await?.context("unknown local item")
}

// Submission responses belong only to the intents captured before the POST.
// Completion events must match the private receipt that is still active.
pub async fn apply(
    tx: &mut Tx<'_>,
    intents: &[Uuid],
    result: &LookupResult,
    integrated: bool,
) -> Result<usize> {
    let rows: Vec<(String, Json<Lookup>, Option<Uuid>, Option<String>, i32)> = sqlx::query_as(
        "SELECT local_id,payload,entity_id,language,attempts FROM metadata_item
         WHERE (state='queued' AND intent=ANY($1))
            OR (cardinality($1)=0 AND state='pending' AND request_id=$2)
         ORDER BY local_id FOR UPDATE",
    )
    .bind(intents)
    .bind(result.request_id)
    .fetch_all(&mut **tx)
    .await?;
    let count = rows.len();
    for (local, Json(input), previous, previous_lang, attempts) in rows {
        let ready = matches!(result.state, LookupState::Ready);
        let invalid = result.request_id.is_nil()
            || matches!(result.state, LookupState::Pending)
            || ready != result.entity_id.is_some()
            || result.entity_id.is_some_and(|id| id.is_nil())
            || (ready && (result.error_code.is_some() || input.evidence.language.is_none()))
            || matches!(result.state, LookupState::NeedsSelection) != !result.candidates.is_empty()
            || result.candidates.iter().any(|hit| {
                hit.kind != input.evidence.kind || hit.candidate.or(hit.id).is_none_or(|id| id.is_nil())
            });
        let mut conflict = ready && input.entity_id.is_some() && input.entity_id != result.entity_id;
        if !invalid && let Some(id) = result.entity_id {
            // A conditional read can return 304. Check the saved edition
            // before attaching it to a new local identity.
            conflict |= sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM metadata_snapshot s
                 WHERE entity_id=$1 AND language=$2 AND edition IS NOT NULL AND (
                    edition#>>'{record,detail,kind}'<>$3 OR EXISTS(
                        SELECT FROM jsonb_each_text($4) claim
                        WHERE edition#>'{record,ids}' ? claim.key
                        AND (edition#>'{record,ids}')->>claim.key<>claim.value)))",
            )
            .bind(id)
            .bind(&input.evidence.language)
            .bind(&input.evidence.kind)
            .bind(Json(&input.evidence.ids))
            .fetch_one(&mut **tx).await?;
        }
        let mut error = if invalid {
            Some("invalid_response".to_owned())
        } else if conflict {
            Some("binding_conflict".to_owned())
        } else if matches!(result.state, LookupState::Failed) {
            let code = result.error_code.as_deref().unwrap_or("provider_failed");
            Some(if attempts >= recovery::RETRIES && recovery::temporary(code) {
                format!("retry_exhausted_{code}")
            } else {
                code.to_owned()
            })
        } else {
            result.error_code.clone()
        };
        if matches!(result.state, LookupState::NoMatch) && error.is_none()
            && previous.is_none() && input.candidate.is_none() && input.entity_id.is_none()
            && matches!(input.evidence.kind.as_str(), "release" | "release_group" | "recording")
        {
            let child: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM media_item i JOIN metadata_item m ON i.id::text=m.local_id
                 WHERE m.local_id=$1 AND i.parent_id IS NOT NULL AND i.available
                    AND m.payload-'key'=m.original AND m.local_edits='{}')",
            ).bind(&local).fetch_one(&mut **tx).await?;
            if child {
                error = Some("parent_required".to_owned());
            }
        }
        let target = result.entity_id.filter(|_| !invalid && !conflict);
        let language = input.evidence.language.as_deref();
        let staged = integrated && target.is_some() && previous.is_some()
            && (previous != target || previous_lang.as_deref() != language);
        sqlx::query(
            "UPDATE metadata_item SET request_id=$2,outcome=$3,
                state=CASE WHEN $4 THEN 'failed' ELSE $3::jsonb->>'state' END,error_code=$5,
                entity_id=coalesce($6,entity_id),
                language=CASE WHEN $6 IS NULL THEN language ELSE $7 END,
                due=CASE WHEN $5='identity_conflict' THEN
                     now()+CASE WHEN identity_rechecks=0 THEN interval '2 minutes' ELSE interval '15 minutes' END
                     ELSE now() END WHERE local_id=$1",
        )
        .bind(&local)
        .bind((!result.request_id.is_nil()).then_some(result.request_id))
        .bind(Json(result))
        .bind(invalid || conflict)
        .bind(&error)
        .bind(target.filter(|_| !staged))
        .bind(language)
        .execute(&mut **tx)
        .await?;
        if let (Some(id), Some(lang)) = (target, language) {
            if staged {
                snapshots::stage(tx, &local, input.key, id, lang).await?;
            }
            snapshots::schedule(tx, id, lang, false).await?;
            if !staged {
                hierarchy::matched(tx, &local).await?;
            }
        } else if error.as_deref() == Some("parent_required") && !invalid {
            hierarchy::dependency(tx, &local).await?;
        }
    }
    Ok(count)
}

pub fn transient(err: &Error) -> bool {
    if matches!(err, Error::Service { code, .. } if matches!(code.as_str(),
        "provider_paused" | "invalid_response" | "invalid_parameters" | "operator_retry_required"
        | "identity_conflict" | "credentials_rejected" | "provider_disabled")) {
        return false;
    }
    matches!(
        err,
        Error::Transport(_)
            | Error::Timeout(_)
            | Error::Service {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}
pub fn code(err: &Error) -> &str {
    match err {
        Error::Service { code, .. } => code,
        Error::Protocol => "invalid_response",
        Error::Timeout(_) => "timeout",
        Error::Transport(_) => "service_unavailable",
        _ => "configuration_error",
    }
}

// A TVmaze link can arrive later than the series itself. Only a single,
// published candidate with both canonical series IDs is eligible. A different
// TVmaze ID, conflicting IMDb ID or an ambiguous list always needs review.
fn verified_series(local: &Claims, published: &Claims) -> bool {
    ["tmdb", "tvdb"].iter().all(|key| local.contains_key(*key))
        && local.iter().all(|(key, value)| match published.get(key) {
            Some(id) => value == id,
            None => key == "tvmaze",
        })
}

async fn check_series(pool: &PgPool, client: &Client) -> Result<()> {
    let rows: Vec<(Json<Lookup>, Json<LookupResult>)> = sqlx::query_as(
        "SELECT m.payload,m.outcome FROM metadata_item m
         JOIN media_item i ON i.id::text=m.local_id JOIN library l ON l.id=i.library_id
         WHERE m.state='needs_selection' AND i.kind IN ('tv','anime') AND l.enrich AND i.available
           AND m.identity_rechecks<2 AND m.due<=now() AND m.original=m.payload-'key'
           AND m.original#>'{evidence,ids}' ?& ARRAY['tmdb','tvdb','tvmaze']
           AND jsonb_array_length(m.outcome->'candidates')=1
           AND m.outcome#>>'{candidates,0,id}' IS NOT NULL
         ORDER BY m.due,m.intent LIMIT 4",
    )
    .fetch_all(pool)
    .await?;
    for (Json(mut input), Json(outcome)) in rows {
        let Some(id) = outcome.candidates.first().and_then(|hit| hit.id) else {
            continue;
        };
        let prior = input.key;
        let found = client
            .record(id, input.evidence.language.as_deref(), None)
            .await;
        let mut next = None;
        let mut retry = false;
        let mut delay = 900.0_f64;
        match found {
            Ok(Read::Found { value, .. }) => {
                let record = value.record;
                if record.id == id
                    && matches!(
                        (input.evidence.kind.as_str(), record.detail),
                        ("tv", Detail::Tv(_)) | ("anime", Detail::Anime(_))
                    )
                    && verified_series(&input.evidence.ids, &record.ids)
                {
                    // Submit verified claims through the normal durable lookup.
                    // Preserve the full local evidence for later scans and edits.
                    input
                        .evidence
                        .ids
                        .retain(|key, _| record.ids.contains_key(key));
                    input.key = Uuid::new_v4();
                    next = Some(input);
                }
            }
            Ok(Read::Pending(p)) => {
                retry = true;
                delay = delay.max(p.retry_after.as_secs_f64());
            }
            Err(ref err) if transient(err) => retry = true,
            _ => {}
        }
        if let Some(next) = next {
            sqlx::query("UPDATE metadata_item SET intent=$2,payload=$3,state='queued',
                request_id=NULL,outcome=NULL,error_code=NULL,identity_rechecks=2,due=now()
                WHERE intent=$1 AND state='needs_selection'")
                .bind(prior).bind(next.key).bind(Json(next)).execute(pool).await?;
        } else {
            sqlx::query(
                "UPDATE metadata_item SET identity_rechecks=CASE WHEN $2
                THEN identity_rechecks+1 ELSE 2 END,due=now()+make_interval(secs=>$3)
                WHERE intent=$1 AND state='needs_selection'",
            )
            .bind(prior)
            .bind(retry)
            .bind(delay)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

pub async fn submit(pool: &PgPool, client: &Client, integrated: bool) -> Result<usize> {
    // Reserve capacity for interactive lookups. A shared queue at capacity
    // should slow this lane without delaying completions or cached records.
    let budget: i64 = sqlx::query_scalar(
        "SELECT CASE WHEN EXISTS(
        SELECT FROM metadata_item WHERE state='queued' AND error_code IN ('queue_full','rate_limited') AND due>now())
        THEN 0 ELSE least(16, 48-count(*)) END
        FROM (SELECT FROM metadata_item WHERE state='pending' LIMIT 48) active",
    )
    .fetch_one(pool)
    .await?;
    if budget == 0 {
        return Ok(0);
    }
    if integrated {
        recovery::requeue(pool, budget).await?;
        let cooling: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM metadata_item
             WHERE state='queued' AND error_code IN ('queue_full','rate_limited') AND due>now())",
        ).fetch_one(pool).await?;
        if cooling {
            return Ok(0);
        }
    }
    check_series(pool, client).await?;
    // The first published provider may not yet know the other providers' IDs.
    // Ask again with identical evidence and a fresh receipt, never remove a
    // conflicting claim or accept a proposed choice. Ignore hand-picked IDs.
    sqlx::query("WITH retry AS (
            SELECT m.local_id,gen_random_uuid() AS intent
            FROM metadata_item m JOIN media_item i ON i.id::text=m.local_id
            JOIN library l ON l.id=i.library_id
            WHERE m.state='failed' AND m.error_code='identity_conflict'
              AND m.identity_rechecks<2 AND m.due<=now() AND i.available AND l.enrich
              AND m.original=m.payload-'key' AND i.kind IN ('movie','tv','anime','artist')
              AND (SELECT count(*) FROM jsonb_object_keys(m.original#>'{evidence,ids}'))>1
            ORDER BY m.due,m.intent LIMIT $1 FOR UPDATE OF m SKIP LOCKED
        ) UPDATE metadata_item m SET intent=r.intent,payload=m.original||jsonb_build_object('key',r.intent),
          state='queued',request_id=NULL,outcome=NULL,error_code=NULL,
          identity_rechecks=m.identity_rechecks+1 FROM retry r WHERE m.local_id=r.local_id")
        .bind(budget).execute(pool).await?;
    let due: Vec<Json<Lookup>> = sqlx::query_scalar(
        "SELECT m.payload FROM metadata_item m
         LEFT JOIN media_item i ON i.id::text=m.local_id
         LEFT JOIN library l ON l.id=i.library_id
         WHERE m.state='queued' AND m.due<=now() AND (i.id IS NULL OR (i.available AND l.enrich))
         ORDER BY m.due,m.intent LIMIT $1",
    )
    .bind(budget)
    .fetch_all(pool)
    .await?;
    // Only the integrated schema supports multiple bindings per receipt.
    // Compare the entire request except its random key, including selections,
    // language and sections. Limit the group to the admission window above.
    let mut groups: Vec<(Lookup, Vec<Uuid>)> = Vec::new();
    for Json(input) in due {
        if integrated && let Some((_, keys)) = groups.iter_mut().find(|(other, _)| {
            let mut same_key = input.clone();
            same_key.key = other.key;
            serde_json::json!(same_key) == serde_json::json!(other)
        }) {
            keys.push(input.key);
        } else {
            let key = input.key;
            groups.push((input, vec![key]));
        }
    }
    let mut sent = 0;
    for (input, keys) in groups {
        if integrated {
            let existing = sqlx::query(
                "WITH active AS (
                     SELECT request_id,due,error_code FROM metadata_item
                     WHERE state='pending' AND payload-'key'=$2::jsonb-'key'
                     ORDER BY due,request_id LIMIT 1 FOR SHARE
                 ) UPDATE metadata_item m SET state='pending',request_id=a.request_id,
                     due=a.due,error_code=a.error_code FROM active a
                   WHERE m.intent=ANY($1) AND m.state='queued'",
            )
            .bind(&keys)
            .bind(Json(&input))
            .execute(pool)
            .await?;
            if existing.rows_affected() != 0 {
                continue;
            }
        }
        match client.lookup(&input).await {
            Ok(Submission::Pending(p)) => {
                sqlx::query(
                    "UPDATE metadata_item SET request_id=$2,state='pending',
                    error_code=NULL,due=now()+make_interval(secs=>$3)
                    WHERE intent=ANY($1) AND state='queued'",
                )
                .bind(&keys)
                .bind(p.id)
                .bind(p.retry_after.as_secs_f64())
                .execute(pool)
                .await?;
            }
            Ok(Submission::Complete(result)) => {
                let mut tx = pool.begin().await?;
                apply(&mut tx, &keys, &result, integrated).await?;
                tx.commit().await?;
                if result.error_code.as_deref() == Some("rate_limited") {
                    break;
                }
            }
            Err(err) => {
                recovery::failure(pool, &keys, None, &err).await?;
                if transient(&err) {
                    break;
                }
            }
        }
        sent += 1;
    }
    Ok(sent)
}
