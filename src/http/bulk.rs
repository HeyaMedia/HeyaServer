//! Short-lived typed undo for account-owned progress.
use super::{
    ApiError,
    client::{Identity, Session, reading},
};
use axum::{
    Json,
    extract::{Path, State},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Scope {
    Catalog,
    Podcast,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Watched {
    pub finished: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow, Default)]
pub struct Change {
    pub changed: i64,
    pub undo: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlayedUndo")]
pub struct Undo {
    undo: Uuid,
}

#[derive(Default, Serialize, JsonSchema)]
pub struct Restored {
    pub restored: u64,
    pub skipped: u64,
}

pub async fn is_audiobook(pool: &PgPool, account: Uuid, item: Uuid) -> Result<bool, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT e.kind = 'audiobook' FROM entities e
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id
         WHERE g.account_id=$1 AND e.id=$2 AND e.available",
    )
    .bind(account)
    .bind(item)
    .fetch_one(pool)
    .await?)
}

async fn begin(
    pool: &PgPool,
    account: Uuid,
    target: Uuid,
    scope: Scope,
) -> Result<Transaction<'_, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM accounts WHERE id=$1 AND NOT disabled FOR UPDATE",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await?;
    if matches!(scope, Scope::Catalog) {
        sqlx::query_scalar::<_, Uuid>(concat!(
            "SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id
             JOIN library_access g ON g.library_id=l.id
             WHERE g.account_id=$1 AND e.id=$2 AND l.removed_at IS NULL AND e.available
               AND e.kind IN ('movie','episode','music_video','season','series')",
            crate::rights::age_open!("e", "$1"),
            "FOR SHARE OF g"
        ))
        .bind(account)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
    }
    Ok(tx)
}

macro_rules! targets {
    () => {
        "root AS (SELECT id,kind,library_id FROM entities WHERE id=$2),
         targets AS (
           SELECT id FROM root WHERE kind IN ('movie','episode','music_video')
           UNION ALL
           SELECT e.id FROM root r JOIN entities s ON s.kind='season' AND s.library_id=r.library_id
             AND ((r.kind='season' AND s.id=r.id) OR (r.kind='series' AND s.parent_id=r.id))
           JOIN entities e ON e.parent_id=s.id AND e.kind='episode' AND e.library_id=r.library_id
           WHERE e.available
         )"
    };
}

const MARK_VIDEO: &str = concat!("WITH ", targets!(), ", changed AS (
    INSERT INTO account_items AS p(account_id,entity_id,position,position_unit,finished,
             updated_at,shelf_changed_at,undo_token,undo_expires_at,undo_root_id)
    SELECT $1,t.id,0,'ms',$3,statement_timestamp(),statement_timestamp(),$4,
             statement_timestamp()+interval '10 minutes',$2
    FROM targets t LEFT JOIN account_items m ON m.position_unit IS NOT NULL AND m.entity_id=t.id AND m.account_id=$1
    WHERE m.entity_id IS NOT NULL OR $3
    ORDER BY t.id
    ON CONFLICT (account_id,entity_id) DO UPDATE SET
      previous_position=p.position, previous_position_unit=p.position_unit,
      previous_finished=p.finished, previous_play_count=p.play_count,
      previous_last_played_at=p.last_played_at, previous_preferred_file_id=p.preferred_file_id,
      previous_continue_hidden=p.continue_hidden, previous_reading_file_id=p.reading_file_id,
      previous_reading_spine_item=p.reading_spine_item, previous_reading_page=p.reading_page,
      previous_reading_progression=p.reading_progression,
      previous_audiobook_chapter_id=p.audiobook_chapter_id, previous_position_unknown=p.position_unknown,
      position=0, position_unit='ms', finished=$3, position_unknown=false, continue_hidden=false,
      updated_at=excluded.updated_at, shelf_changed_at=excluded.shelf_changed_at,
      undo_token=$4, undo_expires_at=excluded.undo_expires_at, undo_root_id=$2
    WHERE (p.position_unit IS NULL AND $3) OR greatest(p.updated_at,p.last_observed_at)<=excluded.updated_at
      AND (p.finished<>$3 OR (NOT $3 AND p.position>0))
    RETURNING 1
) SELECT count(*) FROM changed");

pub async fn apply(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    scope: Scope,
    finished: bool,
) -> Result<Change, ApiError> {
    let mut tx = begin(pool, user, id, scope).await?;
    let token = Uuid::now_v7();
    let changed = match scope {
        Scope::Catalog => {
            let changed: i64 = sqlx::query_scalar(MARK_VIDEO)
                .bind(user)
                .bind(id)
                .bind(finished)
                .bind(token)
                .fetch_one(&mut *tx)
                .await?;
            if changed > 0 {
                sqlx::query("UPDATE account_items SET undo_total=$3 WHERE position_unit IS NOT NULL AND account_id=$1 AND undo_token=$2")
                    .bind(user).bind(token).bind(i32::try_from(changed).map_err(|_| sqlx::Error::Protocol("undo target count exceeds integer range".into()))?)
                    .execute(&mut *tx).await?;
                super::events::notify_watch(&mut tx, user, id).await?;
            }
            changed
        }
        Scope::Podcast => super::listen::bulk_mark(&mut tx, user, id, finished, token).await?,
    };
    tx.commit().await?;
    Ok(Change {
        changed,
        undo: (changed > 0).then_some(token),
    })
}

const RESTORE_VIDEO: &str = concat!("WITH ", targets!(), ", candidates AS MATERIALIZED (
    SELECT p.entity_id, p.undo_total FROM account_items p JOIN targets t ON t.id=p.entity_id
    WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.undo_root_id=$2 AND p.undo_token=$3
      AND p.undo_expires_at>statement_timestamp() ORDER BY p.entity_id FOR UPDATE OF p
), removed AS (
    DELETE FROM account_items p USING candidates c
    WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=c.entity_id AND p.previous_position IS NULL
      AND p.shift_ms IS NULL AND p.shelf_changed_at=p.updated_at RETURNING 1
), cleared AS (
    UPDATE account_items p SET position_unit=NULL FROM candidates c
    WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=c.entity_id AND p.previous_position IS NULL
      AND p.shift_ms IS NOT NULL AND p.shelf_changed_at=p.updated_at RETURNING 1
), restored AS (
    UPDATE account_items p SET position=p.previous_position, position_unit=p.previous_position_unit,
      finished=p.previous_finished, play_count=p.previous_play_count,
      last_played_at=p.previous_last_played_at, preferred_file_id=p.previous_preferred_file_id,
      continue_hidden=p.previous_continue_hidden, reading_file_id=p.previous_reading_file_id,
      reading_spine_item=p.previous_reading_spine_item, reading_page=p.previous_reading_page,
      reading_progression=p.previous_reading_progression,
      audiobook_chapter_id=p.previous_audiobook_chapter_id,
      position_unknown=coalesce(p.previous_position_unknown,false),
      updated_at=statement_timestamp(), shelf_changed_at=statement_timestamp(),
      undo_token=NULL, undo_expires_at=NULL, undo_root_id=NULL, undo_total=NULL,
      previous_position=NULL, previous_position_unit=NULL, previous_finished=NULL,
      previous_play_count=NULL, previous_last_played_at=NULL, previous_preferred_file_id=NULL,
      previous_continue_hidden=NULL, previous_reading_file_id=NULL, previous_reading_spine_item=NULL,
      previous_reading_page=NULL, previous_reading_progression=NULL, previous_audiobook_chapter_id=NULL,
      previous_position_unknown=NULL
    FROM candidates c WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=c.entity_id
      AND p.previous_position IS NOT NULL AND p.shelf_changed_at=p.updated_at RETURNING 1
), skipped AS (
    UPDATE account_items p SET undo_token=NULL, undo_expires_at=NULL, undo_root_id=NULL, undo_total=NULL,
      previous_position=NULL, previous_position_unit=NULL, previous_finished=NULL,
      previous_play_count=NULL, previous_last_played_at=NULL, previous_preferred_file_id=NULL,
      previous_continue_hidden=NULL, previous_reading_file_id=NULL, previous_reading_spine_item=NULL,
      previous_reading_page=NULL, previous_reading_progression=NULL, previous_audiobook_chapter_id=NULL,
      previous_position_unknown=NULL
    FROM candidates c WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=c.entity_id
      AND p.shelf_changed_at<>p.updated_at
) SELECT (SELECT count(*) FROM removed)+(SELECT count(*) FROM cleared)+(SELECT count(*) FROM restored),
         coalesce((SELECT max(undo_total)::bigint FROM candidates),0)");

async fn restore(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    scope: Scope,
    token: Uuid,
) -> Result<Json<Restored>, ApiError> {
    let mut tx = begin(pool, user, id, scope).await?;
    let (restored, total): (i64, i64) = match scope {
        Scope::Catalog => {
            let result: (i64, i64) = sqlx::query_as(RESTORE_VIDEO)
                .bind(user)
                .bind(id)
                .bind(token)
                .fetch_one(&mut *tx)
                .await?;
            if result.0 > 0 {
                super::events::notify_watch(&mut tx, user, id).await?;
            }
            result
        }
        Scope::Podcast => super::listen::bulk_restore(&mut tx, user, id, token).await?,
    };
    tx.commit().await?;
    Ok(Json(Restored {
        restored: restored as u64,
        skipped: total.saturating_sub(restored) as u64,
    }))
}

pub async fn undo_catalog(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Undo>,
) -> Result<Json<Restored>, ApiError> {
    if is_audiobook(&pool, session.user, id).await? {
        Ok(Json(
            reading::undo(&pool, session.user, id, input.undo).await?,
        ))
    } else {
        restore(&pool, session.user, id, Scope::Catalog, input.undo).await
    }
}

pub async fn undo_show(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Undo>,
) -> Result<Json<Restored>, ApiError> {
    restore(&pool, session.user, id, Scope::Podcast, input.undo).await
}
