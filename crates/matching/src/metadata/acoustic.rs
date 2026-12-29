//! Use audio fingerprints as evidence for tracks that did not match. One lookup
//! runs for each file version, after the ordinary matching of its album. The
//! track keeps its state until a candidate passes or needs a review.
use ::server::metadata::acoustic::*;

use crate::sonic::steps::{self, State};

use super::{Tx, acoustid, hierarchy, items, snapshots, work, work::Job};
use anyhow::Result;
use heya_metadata_client::{
    Client, Error, Read, Submission,
    api::{Detail, Discovery, Hit, Lookup, LookupResult, LookupState},
};
use rules::{Local, Verdict};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Errors that concern every lookup. None of them is a miss.
const GATES: [&str; 4] = [
    "provider_disabled",
    "credentials_rejected",
    "provider_paused",
    "lookup_rate_limited",
];
const HOUR: f64 = 3_600.0;
const DAY: f64 = 86_400.0;
/// The search for songs without a fingerprint rests so long after it found none.
const REST: Duration = Duration::from_secs(300);
/// New lookups that can wait for the metadata service at the same time.
const IN_FLIGHT: i64 = 4;

#[derive(sqlx::FromRow)]
struct Attempt {
    track: Uuid,
    file: Uuid,
    stamp: String,
    key: Option<Uuid>,
    attempts: i32,
    error: Option<String>,
}

/// An administrator's fingerprint lookup is the one attempt for this file
/// version. Its review must not start an automatic lookup.
pub(super) async fn asked(pool: &PgPool, file: Uuid, state: &LookupState) -> sqlx::Result<()> {
    let outcome = match state {
        LookupState::NeedsSelection => "review",
        LookupState::NoMatch => "no_match",
        _ => return Ok(()),
    };
    let mut tx = pool.begin().await?;
    end(&mut tx, file, outcome).await?;
    tx.commit().await?;
    Ok(())
}

/// Keep the final answer for a file, whose row the caller may hold.
async fn end(conn: &mut PgConnection, file: Uuid, outcome: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE sonic_analysis SET acoustid_outcome=$2 WHERE file_id=$1")
        .bind(file)
        .bind(outcome)
        .execute(&mut *conn)
        .await?;
    let state = if outcome == "no_match" {
        State::Nothing
    } else {
        State::Done
    };
    steps::note(conn, file, &[(&steps::ACOUSTID, state)]).await
}

/// Ordinary lookups come first. A problem with the key or the server pauses
/// all fingerprint lookups.
async fn may_submit(pool: &PgPool) -> sqlx::Result<bool> {
    let sql = format!(
        "SELECT NOT EXISTS (SELECT FROM file_steps
                WHERE step='acoustid' AND retry_at>now() AND reason=ANY($1))
           AND NOT EXISTS (SELECT FROM entity_metadata m {active} WHERE e.available
                AND m.match_state='queued' AND (m.next_retry_at<=now()
                  OR (m.last_error IN ('queue_full','lookup_rate_limited') AND m.next_retry_at>now())))
           AND (SELECT count(*) FROM (SELECT FROM entity_metadata
                WHERE match_state='pending' LIMIT 48) busy)<44",
        active = work::ACTIVE
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(GATES.as_slice())
        .fetch_one(pool)
        .await
}

/// Fingerprint the unmatched files first. The search reads every unmatched
/// track, so it fills the queue again only once few jobs wait. A paused queue,
/// for example outside work hours, gets no more jobs.
async fn prepare(pool: &PgPool) -> Result<bool> {
    // Until then nobody knows which songs have a fingerprint.
    if !steps::ready(pool).await? {
        return Ok(false);
    }
    let free: i64 = sqlx::query_scalar(
        "SELECT CASE WHEN EXISTS (SELECT FROM river_queue
                WHERE name='audio_preparation' AND paused_at IS NOT NULL) THEN 0::bigint
            ELSE 20-(SELECT count(*) FROM (SELECT FROM river_job
                WHERE kind='track_fingerprint' AND priority=1
                  AND state IN ('available','running','scheduled','retryable','pending')
                LIMIT 20) jobs) END",
    )
    .fetch_one(pool)
    .await?;
    if free < 16 {
        return Ok(false);
    }
    // When the last search found nothing, and among how many unmatched tracks.
    // Another number of them asks again at once, and so does a new start.
    static NOTHING: Mutex<Option<(Instant, i64)>> = Mutex::new(None);
    let nothing = || NOTHING.lock().unwrap_or_else(PoisonError::into_inner);
    let unmatched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM entity_metadata
         WHERE kind='track' AND match_state IN ('no_match','needs_review')",
    )
    .fetch_one(pool)
    .await?;
    if nothing().is_some_and(|(at, of)| of == unmatched && at.elapsed() < REST) {
        return Ok(false);
    }
    let sql = format!(
        "{SILENT} SELECT DISTINCT ON (w.id) f.library_id,f.id,f.content_stamp
         FROM wanted w JOIN entities e ON e.id=w.id
         JOIN entity_files ef ON ef.entity_id=w.id
         JOIN library_files f ON f.id=ef.file_id
         JOIN libraries l ON l.id=f.library_id AND l.kind='music'
         WHERE e.duration_ms BETWEEN 1000 AND 86400000 AND f.status='ok' AND f.class='primary'
           AND f.probed_at IS NOT NULL AND NOT f.rescan_needed AND NOT f.inspection_pending
           AND NOT f.verification_needed
           AND EXISTS (SELECT FROM file_streams t WHERE t.file_id=f.id AND t.kind='audio'
               AND t.source='embedded')
           AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='track_fingerprint'
               AND j.args @> jsonb_build_object('item_id',f.id,'stamp',f.content_stamp))
           AND NOT EXISTS (SELECT FROM file_steps d WHERE d.file_id=f.id AND d.step='fingerprint'
               AND d.stamp=f.content_stamp AND d.state<>'failed')
         ORDER BY w.id,f.id LIMIT $1"
    );
    let files: Vec<(Uuid, Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(free)
        .fetch_all(pool)
        .await?;
    if files.is_empty() {
        *nothing() = Some((Instant::now(), unmatched));
        return Ok(false);
    }
    crate::jobs::media::queue_fingerprints(pool, files).await?;
    Ok(true)
}

pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
) -> Result<bool> {
    // The approval counts even when nobody has the page open any more.
    if !acoustid::settle(pool).await?.connected() {
        return Ok(false);
    }
    let queued = prepare(pool).await?;
    if !may_submit(pool).await? {
        return Ok(queued);
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM file_steps
         WHERE step='acoustid' AND state='waiting' AND retry_at>now()-interval '1 hour'",
    )
    .fetch_one(pool)
    .await?;
    let sql = format!(
        "{WANTED}, chosen AS (
            SELECT DISTINCT ON (w.id) w.id AS track,f.id AS file,f.content_stamp AS stamp,
                d.request_key AS key,coalesce(d.tries,0) AS attempts,d.reason AS error,d.retry_at
            FROM wanted w JOIN entities e ON e.id=w.id AND e.duration_ms BETWEEN 1000 AND 86400000
            JOIN entity_files ef ON ef.entity_id=w.id
            JOIN library_files f ON f.id=ef.file_id
            JOIN sonic_analysis a ON a.file_id=f.id
            LEFT JOIN file_steps d ON d.file_id=f.id AND d.step='acoustid'
                AND d.stamp=f.content_stamp
            WHERE {USABLE} AND NOT {TRIED}
            ORDER BY w.id,d.file_id IS NULL,f.id
         ) SELECT track,file,stamp,key,attempts,error FROM chosen
         WHERE retry_at<=now() OR (retry_at IS NULL AND $1)
         ORDER BY retry_at NULLS LAST,track LIMIT 2"
    );
    let due: Vec<Attempt> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(open < IN_FLIGHT)
        .fetch_all(pool)
        .await?;
    let worked = queued || !due.is_empty();
    for attempt in due {
        // Any failure stops the pass, so one problem costs one request.
        if !look(pool, client, cache, attempt).await? {
            break;
        }
    }
    Ok(worked)
}

enum Step {
    /// The answer is final: matched, review or no_match.
    Done(&'static str),
    /// Try again later. A new key is needed when the old one holds a failure.
    Later {
        error: String,
        seconds: f64,
        new_key: bool,
    },
}

fn later(error: &str, seconds: f64, new_key: bool) -> Step {
    Step::Later {
        error: error.to_owned(),
        seconds,
        new_key,
    }
}

fn backoff(attempts: i32) -> f64 {
    (60.0 * f64::from(1 << attempts.clamp(0, 11))).min(DAY)
}

fn request_error(error: &Error, attempts: i32) -> Step {
    match error {
        Error::Service { code, .. } if code == "provider_paused" => {
            later("provider_paused", HOUR, true)
        }
        Error::Service { status: 429, .. } => {
            later("lookup_rate_limited", backoff(attempts) / 2.0, false)
        }
        // An uncertain submission keeps its key.
        error if work::transient(error) => later(work::code(error), backoff(attempts), false),
        // It holds back every lookup, so ask again soon.
        error if GATES.contains(&work::code(error)) => later(work::code(error), HOUR, true),
        error => later(work::code(error), DAY, true),
    }
}

/// Handle answers that do not hold a decision.
fn unanswered(result: &LookupResult, attempts: i32) -> Step {
    let code = result.error_code.as_deref().unwrap_or("provider_failed");
    match code {
        "provider_disabled" | "credentials_rejected" | "provider_paused" => later(code, HOUR, true),
        "candidate_not_found" => later(code, 60.0, true),
        _ => later(code, backoff(attempts).max(300.0), true),
    }
}

fn waiting(attempts: i32, retry_after: f64) -> Step {
    if attempts >= 12 {
        later("receipt_timeout", DAY, true)
    } else {
        later(
            "pending",
            retry_after.max(10.0 * f64::from(1 << attempts.clamp(0, 6))),
            false,
        )
    }
}

fn derive(label: &[u8], first: Uuid, second: Uuid) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(b"heya:acoustic:v1");
    digest.update(label);
    digest.update(first.as_bytes());
    digest.update(second.as_bytes());
    let mut name = [0; 16];
    name.copy_from_slice(&digest.finalize()[..16]);
    uuid::Builder::from_custom_bytes(name).into_uuid()
}

/// Run one step for one file. Every request repeats under the same key until
/// it has an answer, so no receipt needs its own column.
async fn look(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    attempt: Attempt,
) -> Result<bool> {
    let key = attempt.key.unwrap_or_else(Uuid::now_v7);
    let started = sqlx::query(
        "INSERT INTO file_steps(file_id,step,version,stamp,state,tries,request_key)
         SELECT id,$5,$6,content_stamp,'waiting',$4,$3 FROM library_files
         WHERE id=$1 AND content_stamp=$2
         ON CONFLICT(file_id,step) DO UPDATE SET version=excluded.version,stamp=excluded.stamp,
             state=excluded.state,tries=excluded.tries,request_key=excluded.request_key",
    )
    .bind(attempt.file)
    .bind(&attempt.stamp)
    .bind(key)
    .bind(attempt.attempts)
    .bind(steps::ACOUSTID.name)
    .bind(steps::ACOUSTID.version())
    .execute(pool)
    .await?;
    if started.rows_affected() != 1 {
        return Ok(true);
    }
    let Some(sound) = items::sound(pool, attempt.track, attempt.file).await? else {
        return Ok(true);
    };
    let step = decide(pool, client, cache, &attempt, key, &sound).await?;
    match step {
        Step::Done(outcome) => {
            let mut tx = pool.begin().await?;
            let same: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM library_files WHERE id=$1 AND content_stamp=$2 FOR UPDATE",
            )
            .bind(attempt.file)
            .bind(&attempt.stamp)
            .fetch_optional(&mut *tx)
            .await?;
            if same.is_some() {
                end(&mut tx, attempt.file, outcome).await?;
            }
            tx.commit().await?;
            Ok(true)
        }
        Step::Later {
            mut error,
            seconds,
            new_key,
        } => {
            // A refused key pauses the service. Keep the cause visible.
            if error == "provider_paused"
                && attempt.error.as_deref() == Some("credentials_rejected")
            {
                error = "credentials_rejected".into();
            }
            // Only answers about the key or the server move the shown status.
            let checked = GATES.contains(&error.as_str()) && error != "lookup_rate_limited";
            let go = error == "pending";
            sqlx::query(
                "UPDATE file_steps SET reason=$3,retry_at=now()+make_interval(secs=>$4),
                    state=CASE WHEN $3='pending' THEN 'waiting' ELSE 'failed' END,
                    request_key=CASE WHEN $5 THEN NULL ELSE request_key END,
                    tries=least(tries,30)+1,
                    done_at=CASE WHEN $6 THEN now() ELSE done_at END
                 WHERE file_id=$1 AND step='acoustid' AND stamp=$2",
            )
            .bind(attempt.file)
            .bind(&attempt.stamp)
            .bind(error)
            .bind(seconds)
            .bind(new_key)
            .bind(checked)
            .execute(pool)
            .await?;
            Ok(go)
        }
    }
}

async fn decide(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    attempt: &Attempt,
    key: Uuid,
    sound: &items::Sound,
) -> Result<Step> {
    let result = match acoustid::ask(pool, attempt.file, sound).await? {
        Ok(result) => result,
        Err(error) => return Ok(request_error(&error, attempt.attempts)),
    };
    if result.candidates.is_empty() {
        return Ok(Step::Done("no_match"));
    }
    let Some((local, discovery)) = local(pool, attempt.track, attempt.file).await? else {
        return Ok(later("changed", 60.0, true));
    };
    match rules::judge(&local, &result.candidates) {
        Verdict::Miss => Ok(Step::Done("no_match")),
        Verdict::Review => review(pool, attempt, &discovery, result.request_id).await,
        Verdict::Accept {
            index,
            alternatives,
        } => {
            let accepted = Accepted {
                local,
                discovery,
                hit: &result.candidates[index],
                alternatives,
                receipt: result.request_id,
                key,
            };
            bind(pool, client, cache, attempt, accepted).await
        }
    }
}

/// Lock the track and confirm that it still wants this answer.
async fn still_wanted(tx: &mut Tx<'_>, attempt: &Attempt) -> sqlx::Result<bool> {
    sqlx::query("SELECT id FROM entities WHERE id=$1 FOR UPDATE")
        .bind(attempt.track)
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT entity_id FROM entity_metadata WHERE entity_id=$1 FOR UPDATE")
        .bind(attempt.track)
        .execute(&mut **tx)
        .await?;
    let sql = format!(
        "{WANTED} SELECT EXISTS (SELECT FROM wanted w JOIN library_files f ON f.id=$2
            WHERE w.id=$1 AND f.content_stamp=$3)"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(attempt.track)
        .bind(attempt.file)
        .bind(&attempt.stamp)
        .fetch_one(&mut **tx)
        .await
}

/// A track without its own lookup has no row yet.
async fn placeholder(conn: &mut PgConnection, id: Uuid, language: &str) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,language) VALUES($1,'no_match',$2)
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(language)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

/// Offer the fingerprint candidates to an administrator.
async fn review(
    pool: &PgPool,
    attempt: &Attempt,
    discovery: &Discovery,
    receipt: Uuid,
) -> Result<Step> {
    let mut tx = pool.begin().await?;
    if !still_wanted(&mut tx, attempt).await? {
        return Ok(later("changed", 60.0, true));
    }
    let language = discovery.language.as_deref().unwrap_or("en-US");
    placeholder(&mut tx, attempt.track, language).await?;
    sqlx::query(
        "UPDATE entity_metadata SET match_state='needs_review',lookup_request_key=$2,
            acoustid_receipt=$2,last_error=NULL,next_retry_at=NULL,attempts=0 WHERE entity_id=$1",
    )
    .bind(attempt.track)
    .bind(receipt)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Step::Done("review"))
}

struct Accepted<'a> {
    local: Local,
    discovery: Discovery,
    hit: &'a Hit,
    alternatives: usize,
    receipt: Uuid,
    key: Uuid,
}

/// The ISRCs in the file tags.
async fn codes(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT DISTINCT upper(translate(value,'- ','')) FROM library_files_details
         WHERE file_id=$1 AND key='probe_music_tag_isrc'
           AND upper(translate(value,'- ','')) ~ '^[A-Z]{2}[A-Z0-9]{3}[0-9]{7}$'",
    )
    .bind(file)
    .fetch_all(pool)
    .await
}

/// Resolve the candidate and bind it through the ordinary checks. This is not
/// an administrator's choice: the file's identifiers stay in force.
async fn bind(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    attempt: &Attempt,
    accepted: Accepted<'_>,
) -> Result<Step> {
    let Accepted {
        local,
        discovery,
        hit,
        alternatives,
        receipt,
        key,
    } = accepted;
    let (Some(choice), Some(recording)) = (hit.candidate.or(hit.id), hit.recording.as_ref()) else {
        return review(pool, attempt, &discovery, receipt).await;
    };
    let lookup = Lookup {
        key: derive(b"candidate", key, choice),
        evidence: Discovery {
            kind: discovery.kind.clone(),
            language: discovery.language.clone(),
            ..Default::default()
        },
        sections: Vec::new(),
        candidate: hit.candidate,
        entity_id: hit.candidate.is_none().then_some(choice),
    };
    let result = match client.lookup(&lookup).await {
        Ok(Submission::Complete(result)) => result,
        Ok(Submission::Pending(pending)) => {
            return Ok(waiting(attempt.attempts, pending.retry_after.as_secs_f64()));
        }
        Err(error) => return Ok(request_error(&error, attempt.attempts)),
    };
    let target = match result.state {
        LookupState::Ready if result.error_code.is_none() => {
            match result.entity_id.filter(|id| !id.is_nil()) {
                Some(id) => id,
                None => return Ok(later("invalid_response", DAY, true)),
            }
        }
        LookupState::Pending => return Ok(waiting(attempt.attempts, 0.0)),
        LookupState::NeedsSelection | LookupState::NoMatch => {
            return review(pool, attempt, &discovery, receipt).await;
        }
        _ => return Ok(unanswered(&result, attempt.attempts)),
    };
    let language = discovery.language.clone().unwrap_or_else(|| "en-US".into());
    let tagged = codes(pool, attempt.file).await?;
    let mut shared_code = false;
    if !tagged.is_empty() {
        match client.record(target, Some(&language), None).await {
            Ok(Read::Found { value, .. }) => {
                if let Detail::Recording(recording) = &value.record.detail
                    && !recording.isrcs.is_empty()
                {
                    shared_code = recording.isrcs.iter().any(|code| {
                        tagged.contains(&code.replace(['-', ' '], "").to_ascii_uppercase())
                    });
                    if !shared_code {
                        return review(pool, attempt, &discovery, receipt).await;
                    }
                }
            }
            Ok(Read::Pending(pending)) => {
                return Ok(waiting(attempt.attempts, pending.retry_after.as_secs_f64()));
            }
            // The publication below reports any other answer.
            Ok(_) => {}
            Err(error) => return Ok(request_error(&error, attempt.attempts)),
        }
    }

    let mut tx = pool.begin().await?;
    if !still_wanted(&mut tx, attempt).await? {
        return Ok(later("changed", 60.0, true));
    }
    let created = placeholder(&mut tx, attempt.track, &language).await?;
    let (state, error, attempts): (String, Option<String>, i32) = sqlx::query_as(
        "SELECT match_state,last_error,attempts FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(attempt.track)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let job = Job::find(pool, attempt.track).await?;
    let published = snapshots::initial(pool, client, &job, target, &discovery, cache).await;

    let (now, bound, problem): (String, Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT match_state,provider_entity_key,last_error FROM entity_metadata WHERE entity_id=$1",
    )
    .bind(attempt.track)
    .fetch_one(pool)
    .await?;
    if now == "ready"
        && let Some(bound) = bound
    {
        let result = rules::assess(&local, hit, recording);
        let mut agreed = result.agreed;
        if shared_code {
            agreed.push("isrc");
        }
        sqlx::query(
            "UPDATE entity_metadata SET acoustid_entity=$2,acoustid_receipt=NULL,
                acoustid_score=$3,acoustid_delta_ms=$4,acoustid_agreed=$5,
                acoustid_alternatives=$6 WHERE entity_id=$1",
        )
        .bind(attempt.track)
        .bind(bound)
        .bind(result.score.clamp(0.0, 1.0) as f32)
        .bind(result.delta_ms.unwrap_or_default() as i32)
        .bind(agreed)
        .bind(alternatives as i32)
        .execute(pool)
        .await?;
        return Ok(Step::Done("matched"));
    }
    // Put the earlier state back. The ordinary refresh does not retry an
    // unbound record, so this lane does.
    let refused = now == "failed"
        || problem
            .as_deref()
            .is_some_and(|code| code == "binding_conflict" || code.starts_with("store_"));
    if created {
        sqlx::query(
            "DELETE FROM entity_metadata WHERE entity_id=$1 AND provider_entity_key IS NULL
               AND review_choice_key IS NULL AND dismissed_fingerprint IS NULL",
        )
        .bind(attempt.track)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "UPDATE entity_metadata SET match_state=$2,last_error=$3,attempts=$4,
                next_retry_at=NULL,refresh_request_key=NULL
             WHERE entity_id=$1 AND match_state<>'ready' AND review_choice_key IS NULL",
        )
        .bind(attempt.track)
        .bind(state)
        .bind(error)
        .bind(attempts)
        .execute(pool)
        .await?;
    }
    published?;
    if refused {
        return review(pool, attempt, &discovery, receipt).await;
    }
    Ok(waiting(attempt.attempts, 60.0))
}
