use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgExecutor, PgPool, types::Json as DbJson};
use uuid::Uuid;

use super::{
    ApiError, Page, Session, entry::Section, invalid, limit, page, read_committed, snapshot,
    timed_problem,
};

const VERSION: i16 = 2;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Since {
    since: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Feed {
    cursor: Uuid,
    server_time: DateTime<Utc>,
    sections: BTreeMap<&'static str, Page>,
}

type Revisions = BTreeMap<String, i64>;

fn stale() -> ApiError {
    ApiError::new(StatusCode::GONE, "stale_cursor")
}

pub(super) async fn read(
    session: Result<Session, ApiError>,
    State(pool): State<PgPool>,
    input: Result<Query<Since>, QueryRejection>,
) -> Response {
    let response = match (session, input) {
        (Ok(session), Ok(Query(input))) => read_feed(&pool, session, input).await,
        (Err(error), _) => Err(error),
        (_, Err(_)) => Err(invalid()),
    };
    match response {
        Ok(feed) => Json(feed).into_response(),
        Err(error) => timed_problem(error).into_response(),
    }
}

async fn read_feed(pool: &PgPool, session: Session, input: Since) -> Result<Feed, ApiError> {
    let user = session.user;
    let mut tx = snapshot(pool).await?;
    // Publication and inventory finish in different transactions. Only grants
    // and changes to resolvable media references affect this account's scope.
    let scope: String = sqlx::query_scalar(
        "SELECT md5(coalesce((
            SELECT string_agg(concat_ws('|', l.id, l.visibility_revision), ',' ORDER BY l.id)
            FROM library_access a JOIN library l ON l.id = a.library_id WHERE a.account_id = $1
        ), '') || ':' || coalesce((
            SELECT string_agg(concat_ws('|', id, visibility_revision), ',' ORDER BY id)
            FROM listen_podcast WHERE account_id = $1
        ), ''))",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;

    let previous = if let Some(cursor) = input.since {
        let (DbJson(revisions), expires_at) = sqlx::query_as::<_, (DbJson<Revisions>, DateTime<Utc>)>(
            "SELECT revisions, expires_at FROM profile_cursor
             WHERE account_id = $1 AND cursor = $2 AND version = $3 AND split_part(scope, '/', 1) = $4
               AND expires_at > now()",
        )
        .bind(user)
        .bind(cursor)
        .bind(VERSION)
        .bind(&scope)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(stale)?;
        Some((revisions, expires_at))
    } else {
        None
    };

    let mut revisions: Revisions = Section::ALL
        .iter()
        .map(|section| (section.name().into(), 0))
        .collect();
    revisions.extend(
        sqlx::query_as::<_, (String, i64)>(
            "SELECT section, revision FROM profile_revision WHERE account_id = $1",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?,
    );
    let mut sections = BTreeMap::new();
    for section in Section::ALL {
        let revision = revisions[section.name()];
        let prior = previous
            .as_ref()
            .and_then(|(revisions, _)| revisions.get(section.name()));
        if prior.is_some_and(|prior| *prior > revision) {
            return Err(stale());
        }
        if prior != Some(&revision) {
            let first = page(&mut tx, user, section, revision, None, limit(None)?, true).await?;
            sections.insert(section.name(), first);
        }
    }
    let server_time = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    let cursor = match (input.since, previous) {
        (Some(cursor), Some((_, expires_at))) if sections.is_empty() => {
            if expires_at <= server_time + TimeDelta::days(6) {
                touch_cursor(pool, user, cursor).await?;
            }
            cursor
        }
        _ => store_cursor(pool, user, &format!("{scope}/{}", session.id), revisions).await?,
    };
    Ok(Feed {
        cursor,
        server_time,
        sections,
    })
}

async fn touch_cursor(
    executor: impl PgExecutor<'_>,
    user: Uuid,
    cursor: Uuid,
) -> Result<(), ApiError> {
    // The predicate also limits writes from polls racing to refresh the lease.
    sqlx::query(
        "UPDATE profile_cursor SET expires_at = statement_timestamp() + interval '7 days'
         WHERE account_id=$1 AND cursor=$2 AND expires_at > statement_timestamp()
           AND expires_at <= statement_timestamp() + interval '6 days'",
    )
    .bind(user)
    .bind(cursor)
    .execute(executor)
    .await?;
    Ok(())
}

async fn store_cursor(
    pool: &PgPool,
    user: Uuid,
    scope: &str,
    revisions: Revisions,
) -> Result<Uuid, ApiError> {
    // The cursor records the completed read snapshot. Issuance uses a new
    // transaction so concurrent readers can reuse a cursor another reader minted.
    let mut tx = read_committed(pool).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(814363, hashtext($1::uuid::text))")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    let revisions = DbJson(revisions);
    if let Some((cursor, renew)) = sqlx::query_as::<_, (Uuid, bool)>(
        "SELECT cursor, expires_at <= statement_timestamp() + interval '6 days'
         FROM profile_cursor WHERE account_id=$1 AND version=$2 AND scope=$3
         AND revisions=$4 AND expires_at > clock_timestamp()",
    )
    .bind(user)
    .bind(VERSION)
    .bind(scope)
    .bind(&revisions)
    .fetch_optional(&mut *tx)
    .await?
    {
        if renew {
            touch_cursor(&mut *tx, user, cursor).await?;
        }
        tx.commit().await?;
        return Ok(cursor);
    }

    let cursor: Uuid = sqlx::query_scalar(
        "INSERT INTO profile_cursor (account_id, version, scope, revisions, expires_at)
         VALUES ($1, $2, $3, $4, clock_timestamp() + interval '7 days')
         ON CONFLICT (account_id, version, scope, revisions) DO UPDATE SET
            cursor=excluded.cursor, expires_at=excluded.expires_at RETURNING cursor",
    )
    .bind(user)
    .bind(VERSION)
    .bind(scope)
    .bind(revisions)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "WITH ranked AS (
            SELECT cursor,expires_at,row_number() OVER (
                PARTITION BY split_part(scope, '/', 2) ORDER BY expires_at DESC,cursor DESC
            ) AS session_rank FROM profile_cursor WHERE account_id=$1
         ), excess AS (
            SELECT cursor FROM ranked WHERE cursor<>$2
            ORDER BY (expires_at>now()) DESC,session_rank,expires_at DESC,cursor DESC OFFSET 127
         ) DELETE FROM profile_cursor c USING excess e WHERE c.account_id=$1 AND c.cursor=e.cursor",
    )
    .bind(user)
    .bind(cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if let Err(error) = sqlx::query(
        "WITH expired AS (
            SELECT account_id,cursor FROM profile_cursor WHERE expires_at<=now()
            ORDER BY expires_at,account_id,cursor LIMIT 64 FOR UPDATE SKIP LOCKED
         ) DELETE FROM profile_cursor c USING expired e
         WHERE (c.account_id,c.cursor)=(e.account_id,e.cursor)",
    )
    .execute(pool)
    .await
    {
        tracing::warn!(%error, "could not prune expired profile cursors");
    }
    Ok(cursor)
}
