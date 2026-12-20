//! Validate playback observations and map file positions onto a movie timeline.
use super::{ApiError, Item, Progress, Session, hidden, invalid, unauthorized};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Source {
    item_id: Uuid,
    file_id: Uuid,
    available: bool,
    preferred: bool,
    duration_ms: Option<i64>,
    unknown_position: bool,
}

async fn catalog(
    pool: &PgPool,
    account: Uuid,
    items: &[Uuid],
    file: Option<Uuid>,
) -> sqlx::Result<Vec<Source>> {
    sqlx::query_as(
        "WITH candidates AS (
            SELECT s.item_id,s.position,f.id AS file_id,f.probe,
                f.missing_since IS NULL AND NOT f.retired
                    AND coalesce(NOT(f.probe ? 'error'),false)
                    AND f.probe->>'encrypted' IS DISTINCT FROM 'true' AS available,
                coalesce(p.reading_state#>'{video,files}','[]') ? f.id::text AS preferred,
                coalesce(p.reading_state#>'{video,unknown_position}'='true'::jsonb
                  AND (p.reading_state#>>'{video,observed_at}')::timestamptz>=p.updated_at,false) AS unknown_position
            FROM media_item i JOIN media_source s ON s.item_id=i.id
            JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$1
            JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
            LEFT JOIN media_progress p ON p.account_id=$1 AND p.item_id=i.id
            WHERE i.id=ANY($2) AND i.available AND f.class='primary'
        ), chosen AS (
            SELECT DISTINCT ON (item_id,position) * FROM candidates
            ORDER BY item_id,position,available DESC,(file_id=$3) DESC NULLS LAST,preferred DESC,file_id
        )
        SELECT item_id,file_id,available,preferred,CASE WHEN available THEN facts.duration_ms END AS duration_ms,unknown_position
        FROM chosen CROSS JOIN LATERAL browse_probe_facts(probe) facts
        ORDER BY item_id,position",
    )
    .bind(account).bind(items).bind(file).fetch_all(pool).await
}

pub(super) async fn decorate(pool: &PgPool, user: Uuid, items: &mut [Item]) -> sqlx::Result<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|row| row.kind == "movie")
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut groups = HashMap::<_, Vec<Source>>::new();
    for source in catalog(pool, user, &ids, None).await? {
        groups.entry(source.item_id).or_default().push(source);
    }
    for row in items {
        let Some(parts) = groups.get(&row.id) else {
            continue;
        };
        if parts.len() > 1 {
            row.duration_ms = parts
                .iter()
                .try_fold(0i64, |total, part| total.checked_add(part.duration_ms?));
        } else if let Some(duration) = parts[0].duration_ms {
            row.duration_ms = Some(duration);
        }
        if parts[0].unknown_position {
            row.position = None;
        }
    }
    Ok(())
}

#[derive(Deserialize, PartialEq)]
struct Intent {
    item_id: Uuid,
    file_id: Uuid,
    part_index: usize,
    parts: Vec<Part>,
}

#[derive(Deserialize, PartialEq)]
struct Part {
    index: usize,
    file_id: Uuid,
    start_ms: Option<i64>,
    duration_ms: Option<i64>,
}

impl Intent {
    fn read(value: Value, item: Uuid, file: Uuid) -> Result<Self, ApiError> {
        let shape: Self = serde_json::from_value(value).map_err(|_| hidden())?;
        if shape.item_id != item
            || shape.file_id != file
            || shape
                .parts
                .get(shape.part_index)
                .is_none_or(|part| part.file_id != file)
            || shape.parts.iter().enumerate().any(|(index, part)| {
                part.index != index
                    || part.start_ms.is_some_and(|start| start < 0)
                    || part.duration_ms.is_some_and(|duration| duration < 0)
            })
        {
            return Err(hidden());
        }
        Ok(shape)
    }
}

fn changed() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "rescan_required")
}

#[derive(sqlx::FromRow)]
struct Snapshot {
    intent: Value,
    stamp: String,
    ticket_stamp: String,
    probe: Value,
}

async fn snapshot(
    pool: &PgPool,
    session: &Session,
    item: Uuid,
    playback: Uuid,
    file: Uuid,
) -> Result<Snapshot, ApiError> {
    Ok(sqlx::query_as(
        "SELECT p.plan->'_intent' AS intent,f.stamp,t.stamp AS ticket_stamp,f.probe
         FROM playback p JOIN file_ticket t ON t.digest=p.ticket
         JOIN login_session l ON l.digest=t.session_digest
         JOIN account a ON a.id=l.account_id
         JOIN media_source s ON s.file_id=t.file_id
         JOIN media_item i ON i.id=s.item_id
         JOIN library_access g ON g.account_id=a.id AND g.library_id=i.library_id
         JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
         WHERE p.id=$1 AND l.digest=$2 AND a.id=$3 AND i.id=$4 AND f.id=$5
           AND a.enabled AND i.available AND i.kind IN ('movie','episode')
           AND f.class='primary' AND NOT f.retired AND f.missing_since IS NULL
           AND NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
           AND t.expires_at>now() AND l.expires_at>now() AND p.plan ? '_intent'",
    )
    .bind(playback)
    .bind(&session.digest)
    .bind(session.user)
    .bind(item)
    .bind(file)
    .fetch_one(pool)
    .await?)
}

// Lock the catalog and login first, then the ticket, then its playback row.
// The ticket deleters take the same parent-to-child order.
async fn recheck(
    tx: &mut PgConnection,
    session: &Session,
    item: Uuid,
    playback: Uuid,
    file: Uuid,
    before: &Snapshot,
    intent: &Intent,
) -> Result<(bool, Option<DateTime<Utc>>), ApiError> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM account WHERE id=$1 AND enabled FOR SHARE")
        .bind(session.user)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(unauthorized)?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM login_session WHERE digest=$1 AND account_id=$2 AND expires_at>clock_timestamp() FOR SHARE",
    ).bind(&session.digest).bind(session.user).fetch_optional(&mut *tx).await?.ok_or_else(unauthorized)?;
    let (stamp, last_part): (String, bool) = sqlx::query_as(
        "SELECT f.stamp, NOT EXISTS (
            SELECT FROM media_source later JOIN library_file part ON part.id=later.file_id
            WHERE later.item_id=i.id AND later.position>s.position AND part.library_id=i.library_id
              AND part.class='primary'
         )
         FROM library_access g JOIN media_item i USING(library_id)
         JOIN library_file f ON f.library_id=i.library_id
         JOIN media_source s ON s.item_id=i.id AND s.file_id=f.id
         WHERE g.account_id=$1 AND i.id=$2 AND f.id=$3 AND i.available AND i.kind IN ('movie','episode')
           AND f.class='primary' AND NOT f.retired AND f.missing_since IS NULL
           AND NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
         FOR SHARE OF g,i,f,s",
    )
    .bind(session.user)
    .bind(item)
    .bind(file)
    .fetch_one(&mut *tx)
    .await?;
    let (ticket, ticket_stamp): (Vec<u8>, String) = sqlx::query_as(
        "SELECT t.digest,t.stamp FROM playback p JOIN file_ticket t ON t.digest=p.ticket
         WHERE p.id=$1 AND t.session_digest=$2 AND t.file_id=$3 AND t.expires_at>clock_timestamp()
         FOR SHARE OF t",
    )
    .bind(playback)
    .bind(&session.digest)
    .bind(file)
    .fetch_one(&mut *tx)
    .await?;
    let (current, last_observed): (Value, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT p.plan->'_intent',(p.plan#>>'{_intent,last_observed_at}')::timestamptz
         FROM playback p JOIN file_ticket t ON t.digest=p.ticket
         JOIN login_session l ON l.digest=t.session_digest
         WHERE p.id=$1 AND t.digest=$2 AND t.expires_at>clock_timestamp() AND l.expires_at>clock_timestamp()
           AND p.plan ? '_intent'
         FOR NO KEY UPDATE OF p",
    ).bind(playback).bind(ticket).fetch_one(&mut *tx).await?;
    if Intent::read(current, item, file)? != *intent {
        return Err(hidden());
    }
    if stamp != ticket_stamp || stamp != before.stamp {
        return Err(changed());
    }
    Ok((last_part, last_observed))
}

async fn ended(
    pool: &PgPool,
    file: Uuid,
    probe: &Value,
    duration: Option<i64>,
    position: i64,
) -> sqlx::Result<bool> {
    let Some(duration) = duration.filter(|&ms| ms > 0) else {
        return Ok(false);
    };
    if position >= duration - duration / 20 {
        return Ok(true);
    }
    if position < duration / 2 {
        return Ok(false);
    }
    Ok(crate::library::markers::for_file(pool, file, probe)
        .await?
        .iter()
        .any(|marker| {
            marker.kind == "credits"
                && marker.start_ms >= duration / 2
                && marker.start_ms <= position
                && marker.end_ms >= duration - 1000
        }))
}

struct Observation {
    position: Option<i64>,
    finished: bool,
    files: Vec<Uuid>,
    observed_at: Option<DateTime<Utc>>,
}

async fn persist(
    tx: &mut PgConnection,
    account: Uuid,
    item: Uuid,
    value: Observation,
) -> sqlx::Result<()> {
    let state =
        json!({"video": {"files": value.files, "unknown_position": value.position.is_none()}});
    sqlx::query(
        "WITH stamp AS (SELECT least(coalesce($5,clock_timestamp()),clock_timestamp()) AS observed)
         INSERT INTO media_progress AS p(account_id,item_id,position,unit,finished,updated_at,reading_state)
         SELECT $1,i.id,coalesce($3::bigint,0),'ms',$4,stamp.observed,
            jsonb_set($6,'{video,observed_at}',to_jsonb(stamp.observed))
         FROM media_item i JOIN library_access a USING(library_id) CROSS JOIN stamp
         WHERE i.id=$2 AND i.available AND a.account_id=$1
         ON CONFLICT(account_id,item_id) DO UPDATE SET position=coalesce($3,p.position),unit='ms',
           finished=excluded.finished,
           updated_at=CASE WHEN (p.position,p.finished) IS DISTINCT FROM (coalesce($3,p.position),excluded.finished)
             THEN excluded.updated_at ELSE p.updated_at END,
           continue_hidden=CASE WHEN (p.position,p.finished) IS DISTINCT FROM (coalesce($3,p.position),excluded.finished)
             THEN false ELSE p.continue_hidden END,
           shelf_changed_at=CASE WHEN (p.position,p.finished,p.reading_state#>'{video,files}')
             IS DISTINCT FROM (coalesce($3,p.position),excluded.finished,excluded.reading_state#>'{video,files}')
             OR ($3 IS NOT NULL AND p.reading_state#>'{video,unknown_position}'='true'::jsonb)
             THEN clock_timestamp() ELSE p.shelf_changed_at END,
           reading_state=jsonb_set(p.reading_state,'{video}',
             excluded.reading_state->'video' || jsonb_build_object('unknown_position',
               $3::bigint IS NULL AND coalesce(p.reading_state#>'{video,unknown_position}'='true'::jsonb
                 AND (p.reading_state#>>'{video,observed_at}')::timestamptz>=p.updated_at,false)))
         WHERE greatest(p.updated_at,(p.reading_state#>>'{video,observed_at}')::timestamptz)<excluded.updated_at",
    ).bind(account).bind(item).bind(value.position).bind(value.finished).bind(value.observed_at).bind(state)
        .execute(tx).await?;
    Ok(())
}

pub(super) async fn session_save(
    pool: &PgPool,
    session: &Session,
    item: Uuid,
    playback: Uuid,
    input: &Progress,
) -> Result<(), ApiError> {
    let (Some(file), Some(observed_at)) = (input.file_id, input.observed_at) else {
        return Err(invalid());
    };
    let before = snapshot(pool, session, item, playback, file).await?;
    let intent = Intent::read(before.intent.clone(), item, file)?;
    if before.stamp != before.ticket_stamp {
        return Err(changed());
    }
    let selected = &intent.parts[intent.part_index];
    let duration = selected.duration_ms.filter(|&ms| ms > 0);
    let local = duration.map_or(input.position, |ms| input.position.min(ms));
    let position = selected.start_ms.and_then(|start| start.checked_add(local));
    let finished = intent.part_index == intent.parts.len() - 1
        && ended(pool, file, &before.probe, duration, local).await?;
    let files = intent.parts.iter().map(|part| part.file_id).collect();
    let mut tx = pool.begin().await?;
    let (last_part, last_observed) =
        recheck(&mut tx, session, item, playback, file, &before, &intent).await?;
    if last_observed.is_some_and(|last| observed_at <= last) {
        return Ok(());
    }
    persist(
        &mut tx,
        session.user,
        item,
        Observation {
            position,
            finished: finished && last_part,
            files,
            observed_at: Some(observed_at),
        },
    )
    .await?;
    sqlx::query(
        "UPDATE playback SET plan=jsonb_set(plan,'{_intent,last_observed_at}',to_jsonb($2::timestamptz))
         WHERE id=$1",
    )
    .bind(playback)
    .bind(observed_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn legacy_save(
    pool: &PgPool,
    session: &Session,
    item: Uuid,
    input: &Progress,
) -> Result<(), ApiError> {
    let sources = catalog(pool, session.user, &[item], input.file_id).await?;
    let mut start = Some(0i64);
    let mut playing = None;
    for (index, source) in sources.iter().enumerate() {
        if input.file_id == Some(source.file_id)
            || input.file_id.is_none()
                && source.available
                && start.is_some_and(|start| input.position >= start)
        {
            playing = Some((index, source, start));
        }
        start = start.and_then(|start| start.checked_add(source.duration_ms?));
    }
    let (position, finished) =
        if let Some((index, source, start)) = playing.filter(|(_, source, _)| source.available) {
            let local = if input.file_id.is_some() {
                input.position
            } else {
                input.position - start.unwrap_or_default()
            };
            let finished = if index != sources.len() - 1 {
                false
            } else if input.finished && (sources.len() == 1 || local > 0) {
                true
            } else if source
                .duration_ms
                .is_some_and(|duration| local >= duration / 2)
            {
                let probe: Value = sqlx::query_scalar("SELECT probe FROM library_file WHERE id=$1")
                    .bind(source.file_id)
                    .fetch_one(pool)
                    .await?;
                ended(pool, source.file_id, &probe, source.duration_ms, local).await?
            } else {
                false
            };
            let position = if input.file_id.is_some() && sources.len() > 1 {
                start.and_then(|start| {
                    start.checked_add(source.duration_ms.map_or(local, |ms| local.min(ms)))
                })
            } else {
                Some(input.position)
            };
            (position, finished)
        } else if input.file_id.is_some() {
            return Err(hidden());
        } else {
            (Some(input.position), input.finished && sources.len() <= 1)
        };
    // A legacy position without a source tells us where to resume, but
    // supplies no version preference. Preserve any previous explicit choice.
    let files = sources
        .into_iter()
        .filter(|s| s.available && (s.preferred || input.file_id == Some(s.file_id)))
        .map(|s| s.file_id)
        .collect();
    persist(
        &mut *pool.acquire().await?,
        session.user,
        item,
        Observation {
            position,
            finished,
            files,
            observed_at: input.observed_at,
        },
    )
    .await?;
    Ok(())
}
