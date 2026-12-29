//! Validate playback observations and map file positions onto a movie timeline.
use super::{ApiError, Item, Progress, Session, hidden, invalid, plays, store};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgExecutor, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct Source {
    item_id: Uuid,
    file_id: Uuid,
    available: bool,
    duration_ms: Option<i64>,
    unknown_position: bool,
}

async fn catalog(
    db: impl PgExecutor<'_>,
    account: Uuid,
    items: &[Uuid],
    file: Option<Uuid>,
) -> sqlx::Result<Vec<Source>> {
    sqlx::query_as(concat!(
        "WITH candidates AS (
            SELECT s.entity_id AS item_id,s.part_number,f.id AS file_id,f.duration_ms,
                f.status='ok' AND f.probed_at IS NOT NULL AS available,
                p.preferred_file_id=f.id AS preferred,
                chosen.edition_label=s.edition_label AS same_edition,
                coalesce(p.position_unknown,false) AS unknown_position
            FROM entities i JOIN entity_files s ON s.entity_id=i.id
            JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            JOIN library_files f ON f.id=s.file_id
            JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=l.id
            LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=i.id
            LEFT JOIN entity_files chosen ON chosen.entity_id=i.id AND chosen.file_id=p.preferred_file_id
            WHERE i.id=ANY($2) AND i.available AND f.class='primary'",
        crate::rights::age_open!("i", "$1"),
        "), chosen AS (
            SELECT DISTINCT ON (item_id,part_number) * FROM candidates
            ORDER BY item_id,part_number,available DESC,(file_id=$3) DESC NULLS LAST,
                preferred DESC NULLS LAST,same_edition DESC NULLS LAST,file_id
        )
        SELECT item_id,file_id,available,CASE WHEN available THEN duration_ms END AS duration_ms,unknown_position
        FROM chosen ORDER BY item_id,part_number",
    ))
    .bind(account)
    .bind(items)
    .bind(file)
    .fetch_all(db)
    .await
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

async fn ended(
    db: &mut PgConnection,
    file: Uuid,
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
    // Credits that a preview follows end the episode too.
    let after: Vec<(String, i64)> = sqlx::query_as(
        "SELECT lower(btrim(title)),start_ms FROM segments
         WHERE owner='file' AND file_id=$1 AND kind='chapter' AND title IS NOT NULL AND start_ms>=$2 AND end_ms>=$3",
    )
    .bind(file)
    .bind(duration / 2)
    .bind(duration - 1000)
    .fetch_all(&mut *db)
    .await?;
    let end = after
        .iter()
        .filter(|(name, _)| crate::library::markers::preview(name))
        .map(|&(_, start)| start)
        .min()
        .unwrap_or(duration);
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM segments WHERE owner='file' AND file_id=$1
           AND (kind='credits' OR kind='chapter' AND lower(btrim(title))=ANY($5))
           AND start_ms>=CASE WHEN source='local' THEN $2 ELSE $6 END
           AND start_ms<=$3 AND end_ms>=$4)",
    )
    .bind(file)
    .bind(duration / 2)
    .bind(position)
    .bind(end - 1000)
    .bind(crate::library::markers::CREDITS)
    // A wrong time from an online service must not finish a film early.
    .bind(duration / 4 * 3)
    .fetch_one(db)
    .await
}

/// A file that holds several episodes finishes all of them. A player reports
/// progress for one, and the others must not come up next.
async fn finish_file(
    tx: &mut PgConnection,
    account: Uuid,
    item: Uuid,
    file: Uuid,
    observed_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let others: Vec<(Uuid, Option<i64>)> = sqlx::query_as(
        "SELECT e.id,f.duration_ms FROM entity_files played
         JOIN entities i ON i.id=played.entity_id AND i.kind='episode'
         JOIN entity_files other ON other.file_id=played.file_id
             AND other.library_id=played.library_id AND other.entity_id<>played.entity_id
         JOIN entities e ON e.id=other.entity_id AND e.kind='episode' AND e.available
         JOIN library_files f ON f.id=other.file_id
         WHERE played.entity_id=$1 AND played.file_id=$2
         ORDER BY e.id",
    )
    .bind(item)
    .bind(file)
    .fetch_all(&mut *tx)
    .await?;
    for (other, duration) in others {
        store::persist(
            tx,
            account,
            other,
            store::Observation {
                position: duration,
                finished: true,
                preferred_file: Some(file),
                observed_at: Some(observed_at),
                record_played_at: true,
            },
        )
        .await?;
    }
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
    let mut tx = pool.begin().await?;
    store::target(&mut tx, session, item, &["movie", "episode"]).await?;
    let ticket = store::ticket(&mut tx, session, item, playback, file).await?;
    if ticket
        .last_observed_at
        .is_some_and(|last| observed_at <= last)
    {
        return Ok(());
    }
    let duration = ticket.part_duration_ms.filter(|&ms| ms > 0);
    let local = duration.map_or(input.position, |ms| input.position.min(ms));
    let position = ticket
        .part_start_ms
        .and_then(|start| start.checked_add(local));
    let finished = ticket.last_part && ended(&mut tx, file, duration, local).await?;
    let applied = store::persist(
        &mut tx,
        session.user,
        item,
        store::Observation {
            position,
            finished,
            preferred_file: Some(file),
            observed_at: Some(observed_at),
            record_played_at: true,
        },
    )
    .await?;
    // A refused observation says nothing about the other episodes either.
    if applied && finished {
        finish_file(&mut tx, session.user, item, file, observed_at).await?;
    }
    if let Some(position) = position {
        plays::watched(
            &mut tx,
            session,
            item,
            Some(playback),
            position,
            duration,
            finished,
        )
        .await?;
    }
    sqlx::query("UPDATE playbacks SET last_observed_at=$2,heard_at=clock_timestamp() WHERE id=$1")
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
    let mut tx = pool.begin().await?;
    store::target(&mut tx, session, item, &["movie", "episode"]).await?;
    if let Some(file) = input.file_id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT f.id FROM entity_files link JOIN library_files f ON f.id=link.file_id
             WHERE link.entity_id=$1 AND f.id=$2 AND f.status='ok' AND f.probed_at IS NOT NULL
             FOR SHARE OF f,link",
        )
        .bind(item)
        .bind(file)
        .fetch_one(&mut *tx)
        .await?;
    }
    let sources = catalog(&mut *tx, session.user, &[item], input.file_id).await?;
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
            } else {
                ended(&mut tx, source.file_id, source.duration_ms, local).await?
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
    // Every episode of one file gets the same time, so Continue ranks them together.
    let observed_at = match input.observed_at {
        Some(at) => at,
        None => {
            sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?
        }
    };
    let applied = store::persist(
        &mut tx,
        session.user,
        item,
        store::Observation {
            position,
            finished,
            preferred_file: input.file_id,
            observed_at: Some(observed_at),
            record_played_at: true,
        },
    )
    .await?;
    let played = input.file_id.or_else(|| match sources.as_slice() {
        [only] => Some(only.file_id),
        _ => playing.map(|(_, source, _)| source.file_id),
    });
    if let Some(file) = played.filter(|_| applied && finished) {
        finish_file(&mut tx, session.user, item, file, observed_at).await?;
    }
    if let Some(position) = position {
        let duration = sources.iter().find_map(|source| source.duration_ms);
        plays::watched(&mut tx, session, item, None, position, duration, finished).await?;
    }
    tx.commit().await?;
    Ok(())
}
