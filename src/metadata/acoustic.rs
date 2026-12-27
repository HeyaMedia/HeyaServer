//! Use audio fingerprints as evidence for tracks that did not match. One lookup
//! runs for each file version, after the ordinary matching of its album. The
//! track keeps its state until a candidate passes or needs a review.
mod rules;

use super::{Tx, documents, evidence, hierarchy, items, snapshots, work, work::Job};
use anyhow::Result;
use heya_metadata_client::{
    Client, Error, Read, Submission,
    api::{Detail, Discovery, FingerprintLookup, Hit, Lookup, LookupResult, LookupState},
};
use rules::{Local, Verdict};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Errors that concern every lookup. None of them is a miss.
const GATES: [&str; 5] = [
    "provider_disabled",
    "credentials_rejected",
    "provider_paused",
    "outdated_server",
    "lookup_rate_limited",
];
const HOUR: f64 = 3_600.0;
const DAY: f64 = 86_400.0;
/// The search for songs without a fingerprint rests so long after it found none.
const REST: Duration = Duration::from_secs(300);
/// New lookups that can wait for the metadata service at the same time.
const IN_FLIGHT: i64 = 4;

/// Tracks that did not match and whose album matching has finished. An
/// administrator has not chosen or dismissed anything for them.
macro_rules! wanted {
    ($more:literal, $from:literal) => {
        concat!(
            "WITH unmatched AS MATERIALIZED (
    SELECT entity_id AS id FROM entity_metadata
    WHERE kind='track' AND match_state IN ('no_match','needs_review')
    UNION ALL
    -- The titles without a row are a short list of their own.
    SELECT t.id FROM entities_unlisted u
    CROSS JOIN LATERAL (SELECT id,kind,available FROM entities WHERE id=u.entity_id OFFSET 0) t
    WHERE t.kind='track' AND t.available
      AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=t.id)
)",
            $more,
            ", wanted AS (
    -- A few thousand of all tracks: each is looked up by its key, not joined to all.
    SELECT e.id FROM ",
            $from,
            " unmatched
    CROSS JOIN LATERAL (SELECT * FROM entities x WHERE x.id=unmatched.id OFFSET 0) e
    JOIN entities p ON p.id=e.parent_id
    LEFT JOIN entity_metadata m ON m.entity_id=e.id
    LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
    LEFT JOIN entity_metadata gm ON gm.entity_id=p.parent_id
    WHERE e.available AND e.kind='track'
      -- An array, not a join: the planner expected one library here and
      -- looked every track up once for each.
      AND e.library_id=ANY(ARRAY(SELECT l.id FROM libraries l
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
          AND c.key='metadata_lookups' AND c.value='true'
        WHERE l.removed_at IS NULL))
      AND (m.entity_id IS NULL OR (m.match_state IN ('no_match','needs_review')
        AND m.provider_entity_key IS NULL AND m.document_key IS NULL AND m.next_retry_at IS NULL
        AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL))
      AND (pm.entity_id IS NOT NULL OR gm.entity_id IS NOT NULL)
      AND (pm.entity_id IS NULL OR (pm.match_state NOT IN ('queued','pending') AND pm.next_retry_at IS NULL))
      AND (gm.entity_id IS NULL OR (gm.match_state NOT IN ('queued','pending') AND gm.next_retry_at IS NULL))
)"
        )
    };
}
const WANTED: &str = wanted!("", "unmatched");
/// Those of them without any fingerprint. Nearly all have one, so this is asked
/// before anything else about them.
const SILENT: &str = wanted!(
    ", silent AS MATERIALIZED (
    SELECT u.id FROM unmatched u WHERE NOT EXISTS (SELECT FROM entity_files y
        JOIN sonic_analysis s ON s.file_id=y.file_id
        WHERE y.entity_id=u.id AND octet_length(s.fingerprint)>0))",
    "silent"
);

/// A file whose sound can be sent. `f` is the file and `a` its analysis.
const USABLE: &str = "f.status='ok' AND f.class='primary' AND NOT f.rescan_needed
    AND octet_length(a.fingerprint) BETWEEN 64 AND 65536 AND octet_length(a.fingerprint)%4=0";

/// The current version of a file of track `w` has a final answer.
const TRIED: &str = "EXISTS (SELECT FROM entity_files x
    JOIN library_files g ON g.id=x.file_id
    JOIN sonic_analysis s ON s.file_id=g.id AND s.acoustid_stamp=g.content_stamp
    WHERE x.entity_id=w.id AND s.acoustid_outcome IS NOT NULL)";

#[derive(sqlx::FromRow)]
struct Attempt {
    track: Uuid,
    file: Uuid,
    stamp: String,
    key: Option<Uuid>,
    attempts: i32,
    error: Option<String>,
}

/// Why a fingerprint bound a record.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct FingerprintMatch {
    /// AcoustID score from 0 to 1.
    score: f32,
    duration_difference_ms: i32,
    /// What agreed: duration, title, artist, album, recording_id or isrc.
    agreed: Vec<String>,
    /// Other recordings of the same song that also passed.
    alternatives: i32,
}

/// How one fingerprint review candidate compares with the local file.
#[derive(Serialize, JsonSchema)]
pub(crate) struct FingerprintCandidate {
    /// The candidate token or catalog ID of the candidate.
    choice: Uuid,
    score: f64,
    duration_difference_ms: Option<u64>,
    /// What agreed: duration, title, artist, album or recording_id.
    agreed: Vec<&'static str>,
    /// Why it was not accepted: score, duration, title, artist, version,
    /// recording_id or album. Empty if only another candidate or a binding
    /// check prevented the match.
    held: Vec<&'static str>,
}

#[derive(Clone, Default, Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct FingerprintSummary {
    /// Result of the latest answered lookup.
    #[schemars(extend("enum" = ["unknown","working","not_configured","refused","paused","outdated_server"]))]
    status: String,
    /// Unmatched tracks without a final answer for their current file.
    waiting: i64,
    /// Tracks with a final answer, including matched tracks.
    tried: i64,
    /// Tracks that are bound by their fingerprint.
    matched: i64,
}

pub(crate) async fn summary(pool: &PgPool) -> sqlx::Result<FingerprintSummary> {
    let sql = format!(
        "{WANTED}, asked AS MATERIALIZED (
            -- Few songs have an answer, so they are read once and not looked for
            -- behind each unmatched song. The same condition as TRIED.
            SELECT DISTINCT x.entity_id FROM sonic_analysis s
            JOIN library_files g ON g.id=s.file_id AND g.content_stamp=s.acoustid_stamp
            JOIN entity_files x ON x.file_id=g.id
            WHERE s.acoustid_outcome IS NOT NULL
         ) SELECT
         coalesce((SELECT CASE acoustid_error WHEN 'provider_disabled' THEN 'not_configured'
                WHEN 'credentials_rejected' THEN 'refused' WHEN 'provider_paused' THEN 'paused'
                WHEN 'outdated_server' THEN 'outdated_server' ELSE 'working' END
            FROM sonic_analysis WHERE acoustid_checked_at IS NOT NULL
            ORDER BY acoustid_checked_at DESC LIMIT 1),'unknown') AS status,
         (SELECT count(*) FROM wanted w WHERE w.id NOT IN (SELECT entity_id FROM asked)) AS waiting,
         (SELECT count(*) FROM asked a JOIN entities e ON e.id=a.entity_id AND e.available) AS tried,
         (SELECT count(*) FROM entity_metadata m JOIN entities e ON e.id=m.entity_id AND e.available
            WHERE m.acoustid_entity IS NOT NULL AND m.acoustid_entity=m.provider_entity_key
              AND m.review_choice_key IS NULL) AS matched"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
}

/// The fingerprint evidence of the items that a fingerprint still binds.
pub(crate) async fn matches(
    pool: &PgPool,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, FingerprintMatch>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        entity_id: Uuid,
        #[sqlx(flatten)]
        found: FingerprintMatch,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT entity_id,acoustid_score AS score,acoustid_delta_ms AS duration_difference_ms,
                acoustid_agreed AS agreed,acoustid_alternatives AS alternatives
         FROM entity_metadata WHERE entity_id=ANY($1) AND acoustid_entity=provider_entity_key
           AND review_choice_key IS NULL AND acoustid_score IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.entity_id, row.found))
        .collect())
}

/// Compare the candidates of a review with the file that was looked up.
pub(crate) async fn candidates(
    pool: &PgPool,
    id: Uuid,
    hits: &[Hit],
) -> Result<Vec<FingerprintCandidate>> {
    if hits.iter().all(|hit| hit.recording.is_none()) {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT f.id FROM entity_files ef JOIN library_files f ON f.id=ef.file_id
         JOIN sonic_analysis a ON a.file_id=f.id WHERE ef.entity_id=$1 AND {USABLE}
         ORDER BY (a.acoustid_outcome='review') DESC NULLS LAST,f.id LIMIT 1"
    );
    let Some(file) = sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(Vec::new());
    };
    let Some((local, _)) = local(pool, id, file).await? else {
        return Ok(Vec::new());
    };
    Ok(hits
        .iter()
        .filter_map(|hit| {
            let recording = hit.recording.as_ref()?;
            let result = rules::assess(&local, hit, recording);
            Some(FingerprintCandidate {
                choice: hit.candidate.or(hit.id)?,
                score: result.score,
                duration_difference_ms: result.delta_ms,
                agreed: result.agreed,
                held: result.held,
            })
        })
        .collect())
}

/// An administrator's fingerprint lookup is the one attempt for this file
/// version. Its review must not start an automatic lookup.
pub(super) async fn asked(pool: &PgPool, file: Uuid, state: &LookupState) -> sqlx::Result<()> {
    let outcome = match state {
        LookupState::NeedsSelection => "review",
        LookupState::NoMatch => "no_match",
        _ => return Ok(()),
    };
    sqlx::query(
        "UPDATE sonic_analysis a SET acoustid_stamp=f.content_stamp,acoustid_outcome=$2,
            acoustid_key=NULL,acoustid_retry_at=NULL,acoustid_error=NULL
         FROM library_files f WHERE a.file_id=$1 AND f.id=a.file_id",
    )
    .bind(file)
    .bind(outcome)
    .execute(pool)
    .await?;
    Ok(())
}

/// Candidate tokens expire after 15 minutes. An automatic review can wait much
/// longer, so ask again before an administrator chooses. The service answers
/// from its cache and issues new tokens only for expired ones.
pub(super) async fn renew_review(pool: &PgPool, client: &Client, id: Uuid) -> Result<()> {
    let sql = format!(
        "SELECT m.acoustid_receipt,f.id FROM entity_metadata m
         JOIN entity_files ef ON ef.entity_id=m.entity_id
         JOIN library_files f ON f.id=ef.file_id
         JOIN sonic_analysis a ON a.file_id=f.id AND a.acoustid_stamp=f.content_stamp
         WHERE m.entity_id=$1 AND m.match_state='needs_review' AND m.lookup_request_key=m.acoustid_receipt
           AND a.acoustid_outcome='review' AND a.acoustid_checked_at<now()-interval '1 minute'
           AND {USABLE} LIMIT 1"
    );
    let Some((receipt, file)) = sqlx::query_as::<_, (Uuid, Uuid)>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(());
    };
    // The same key replays a lookup that was still pending on the last visit.
    let key = derive(b"renew", receipt, id);
    let Some(request) = items::acoustic_input(pool, id, file, Some(key)).await? else {
        return Ok(());
    };
    let Ok(Submission::Complete(result)) = client.lookup_fingerprint(&request).await else {
        return Ok(());
    };
    if !matches!(result.state, LookupState::NeedsSelection) || result.request_id.is_nil() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE entity_metadata SET lookup_request_key=$3,acoustid_receipt=$3
         WHERE entity_id=$1 AND match_state='needs_review' AND lookup_request_key=$2",
    )
    .bind(id)
    .bind(receipt)
    .bind(result.request_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE sonic_analysis SET acoustid_checked_at=now() WHERE file_id=$1")
        .bind(file)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Ordinary lookups come first. A problem with the key or the server pauses
/// all fingerprint lookups.
async fn may_submit(pool: &PgPool) -> sqlx::Result<bool> {
    let sql = format!(
        "SELECT NOT EXISTS (SELECT FROM sonic_analysis
                WHERE acoustid_retry_at>now() AND acoustid_error=ANY($1))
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
         LEFT JOIN sonic_analysis a ON a.file_id=f.id
         WHERE e.duration_ms BETWEEN 1000 AND 86400000 AND f.status='ok' AND f.class='primary'
           AND f.probed_at IS NOT NULL AND NOT f.rescan_needed AND NOT f.inspection_pending
           AND NOT f.verification_needed AND coalesce(octet_length(a.fingerprint),0)=0
           AND EXISTS (SELECT FROM file_streams t WHERE t.file_id=f.id AND t.kind='audio'
               AND t.source='embedded')
           AND NOT EXISTS (SELECT FROM river_job j WHERE j.kind='track_fingerprint'
               AND j.args @> jsonb_build_object('item_id',f.id,'stamp',f.content_stamp))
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
    let queued = prepare(pool).await?;
    if !may_submit(pool).await? {
        return Ok(queued);
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sonic_analysis
         WHERE acoustid_retry_at>now()-interval '1 hour' AND acoustid_error='pending'",
    )
    .fetch_one(pool)
    .await?;
    let sql = format!(
        "{WANTED}, chosen AS (
            SELECT DISTINCT ON (w.id) w.id AS track,f.id AS file,f.content_stamp AS stamp,
                CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_key END AS key,
                CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_attempts ELSE 0 END AS attempts,
                CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_error END AS error,
                CASE WHEN a.acoustid_stamp=f.content_stamp THEN a.acoustid_retry_at END AS retry_at
            FROM wanted w JOIN entities e ON e.id=w.id AND e.duration_ms BETWEEN 1000 AND 86400000
            JOIN entity_files ef ON ef.entity_id=w.id
            JOIN library_files f ON f.id=ef.file_id
            JOIN sonic_analysis a ON a.file_id=f.id
            WHERE {USABLE} AND NOT {TRIED}
            ORDER BY w.id,(a.acoustid_stamp=f.content_stamp) DESC NULLS LAST,f.id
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
        Error::Service { status: 429, .. } => later("lookup_rate_limited", 30.0, false),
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
        "UPDATE sonic_analysis a SET acoustid_stamp=$2,acoustid_key=$3,acoustid_attempts=$4,
            acoustid_outcome=NULL FROM library_files f
         WHERE a.file_id=$1 AND f.id=a.file_id AND f.content_stamp=$2",
    )
    .bind(attempt.file)
    .bind(&attempt.stamp)
    .bind(key)
    .bind(attempt.attempts)
    .execute(pool)
    .await?;
    if started.rows_affected() != 1 {
        return Ok(true);
    }
    let Some(request) = items::acoustic_input(pool, attempt.track, attempt.file, Some(key)).await?
    else {
        return Ok(true);
    };
    let step = decide(pool, client, cache, &attempt, &request).await?;
    match step {
        Step::Done(outcome) => {
            sqlx::query(
                "UPDATE sonic_analysis SET acoustid_outcome=$3,acoustid_retry_at=NULL,
                    acoustid_error=NULL,acoustid_checked_at=now()
                 WHERE file_id=$1 AND acoustid_stamp=$2",
            )
            .bind(attempt.file)
            .bind(&attempt.stamp)
            .bind(outcome)
            .execute(pool)
            .await?;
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
                "UPDATE sonic_analysis SET acoustid_error=$3,
                    acoustid_retry_at=now()+make_interval(secs=>$4),
                    acoustid_key=CASE WHEN $5 THEN NULL ELSE acoustid_key END,
                    acoustid_attempts=least(acoustid_attempts,30)+1,
                    acoustid_checked_at=CASE WHEN $6 THEN now() ELSE acoustid_checked_at END
                 WHERE file_id=$1 AND acoustid_stamp=$2",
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
    request: &FingerprintLookup,
) -> Result<Step> {
    let result = match client.lookup_fingerprint(request).await {
        Ok(Submission::Complete(result)) if !result.request_id.is_nil() => result,
        Ok(Submission::Pending(receipt)) => {
            return Ok(waiting(attempt.attempts, receipt.retry_after.as_secs_f64()));
        }
        Ok(_) => return Ok(later("invalid_response", DAY, true)),
        Err(error) => return Ok(request_error(&error, attempt.attempts)),
    };
    match result.state {
        LookupState::NoMatch => return Ok(Step::Done("no_match")),
        LookupState::Pending => return Ok(waiting(attempt.attempts, 0.0)),
        LookupState::NeedsSelection => {}
        _ => return Ok(unanswered(&result, attempt.attempts)),
    }
    if result.candidates.is_empty() {
        return Ok(Step::Done("no_match"));
    }
    if result.candidates.iter().any(|hit| hit.recording.is_none()) {
        return Ok(later("outdated_server", HOUR, true));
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
                key: request.key,
            };
            bind(pool, client, cache, attempt, accepted).await
        }
    }
}

/// Gather the local evidence of one file. The second value is the ordinary
/// lookup evidence, which the binding checks compare.
async fn local(pool: &PgPool, track: Uuid, file: Uuid) -> Result<Option<(Local, Discovery)>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        duration_ms: Option<i64>,
        path: String,
        album: String,
        document: Option<String>,
        language: String,
    }
    let Some(row) = sqlx::query_as::<_, Row>(
        "SELECT e.duration_ms,f.path,p.title AS album,
            CASE WHEN pm.provider_entity_key IS NOT NULL THEN pm.document_key END AS document,
            coalesce(m.language,pm.language,gm.language,'en-US') AS language
         FROM entities e JOIN entities p ON p.id=e.parent_id
         JOIN library_files f ON f.id=$2
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
         LEFT JOIN entity_metadata gm ON gm.entity_id=p.parent_id
         WHERE e.id=$1 AND e.available",
    )
    .bind(track)
    .bind(file)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let Some(discovery) =
        evidence::load(&mut *pool.acquire().await?, track, Some(&row.language)).await?
    else {
        return Ok(None);
    };
    let bound = match row.document.as_deref() {
        Some(key) => {
            let document = documents::document(key).await?;
            let record = &document["record"];
            let group = (record["detail"]["kind"] == "release_group")
                .then(|| record["ids"]["musicbrainz"].as_str())
                .flatten()
                .and_then(evidence::tag_mbid);
            record["title"]
                .as_str()
                .map(|title| (title.to_owned(), group))
        }
        None => None,
    };
    let local = Local {
        title: discovery.query.clone(),
        stem: std::path::Path::new(&row.path)
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        artist: discovery.hints.as_ref().and_then(|h| h.artist.clone()),
        duration_ms: row.duration_ms.unwrap_or_default(),
        mbid: discovery
            .ids
            .get("musicbrainz")
            .and_then(|id| evidence::tag_mbid(id)),
        album_title: row.album,
        bound,
    };
    Ok(Some((local, discovery)))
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
