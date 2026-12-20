//! Short-lived undo for account-owned episode progress. The server stores
//! the prior positions. A token can only affect the original account and scope.
use super::{
    ApiError,
    client::{Identity, Session, hidden, reading},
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
pub(super) enum Scope {
    Catalog,
    Podcast,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Podcast => "podcast",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Watched {
    pub(super) finished: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow, Default)]
pub(super) struct Change {
    pub(super) changed: i64,
    pub(super) undo: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Undo {
    undo: Uuid,
}

#[derive(Default, Serialize, JsonSchema)]
pub(super) struct Restored {
    pub(super) restored: u64,
    pub(super) skipped: u64,
}

pub(super) async fn is_audiobook(
    pool: &PgPool,
    account: Uuid,
    item: Uuid,
) -> Result<bool, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT i.kind='audiobook' FROM media_item i
        JOIN library_access a USING(library_id) WHERE i.id=$1 AND a.account_id=$2 AND i.available",
    )
    .bind(item)
    .bind(account)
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
    // Serialize bulk edits and restores for this account, including when a
    // show and one of its seasons overlap. A player can still report progress.
    let check = match scope {
        Scope::Catalog => "SELECT a.id FROM account a JOIN library_access g ON g.account_id=a.id
            JOIN browse_item b ON b.library_id=g.library_id
            WHERE a.id=$1 AND a.enabled AND b.id=$2 AND b.kind IN ('movie','episode','season','tv','anime')
            FOR UPDATE OF a FOR SHARE OF g",
        Scope::Podcast => "SELECT a.id FROM account a JOIN listen_podcast p ON p.account_id=a.id
            WHERE a.id=$1 AND a.enabled AND p.id=$2 FOR UPDATE OF a,p",
    };
    sqlx::query_scalar::<_, Uuid>(check)
        .bind(account)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
    Ok(tx)
}

macro_rules! targets {
    () => {
        "root AS (SELECT id,kind,library_id FROM browse_item WHERE id=$2),
         targets AS (
           SELECT id FROM root WHERE kind IN ('movie','episode')
           UNION ALL
           SELECT e.id FROM root r JOIN browse_item s ON s.kind='season' AND s.library_id=r.library_id
             AND ((r.kind='season' AND s.id=r.id) OR (r.kind IN ('tv','anime') AND s.parent_id=r.id))
           JOIN browse_item e ON e.parent_id=s.id AND e.kind='episode' AND e.library_id=r.library_id
         )"
    };
}

macro_rules! receipt {
    () => {
        "INSERT INTO progress_undo AS prior(account_id,scope,target,entries,applied_at)
         SELECT $1,$4,$2,jsonb_agg(snapshot),statement_timestamp() FROM changed HAVING count(*)>0
         ON CONFLICT(account_id,scope,target) DO UPDATE SET
            token=excluded.token,entries=excluded.entries,applied_at=excluded.applied_at
         RETURNING jsonb_array_length(entries)::bigint AS changed,token AS undo"
    };
}

// PostgreSQL 18 returns the row as it was immediately before each write.
// This avoids taking a stale snapshot while another device is playing.
const MARK_VIDEO:&str=concat!("WITH ",targets!(),", changed AS (
    INSERT INTO media_progress AS p(account_id,item_id,position,unit,finished,updated_at,shelf_changed_at)
    SELECT $1,t.id,0,'ms',$3,statement_timestamp(),statement_timestamp()
    FROM targets t LEFT JOIN media_progress m ON m.item_id=t.id AND m.account_id=$1
    WHERE m.item_id IS NOT NULL OR $3
    ORDER BY t.id
    ON CONFLICT (account_id,item_id) DO UPDATE SET position=0,unit='ms',finished=$3,
      updated_at=excluded.updated_at,continue_hidden=false,shelf_changed_at=excluded.shelf_changed_at
    WHERE p.updated_at<=excluded.updated_at AND (p.finished<>$3 OR (NOT $3 AND p.position>0))
    RETURNING jsonb_build_object('id',new.item_id,'ms',old.position,'done',old.finished,
        'hidden',old.continue_hidden,'stamp',old.updated_at) AS snapshot
) ",receipt!());

const MARK_SHOW:&str=concat!("WITH changed AS (
    UPDATE listen_episode SET position_ms=0,finished=$3,progress_at=statement_timestamp()
    WHERE podcast_id=$2 AND (finished<>$3 OR (NOT $3 AND position_ms>0))
      AND (progress_at IS NULL OR progress_at<=statement_timestamp())
    RETURNING jsonb_build_object('id',new.id,'ms',old.position_ms,'done',old.finished,'stamp',old.progress_at) AS snapshot
) ",receipt!());

pub(super) async fn apply(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    scope: Scope,
    finished: bool,
) -> Result<Change, ApiError> {
    let mut tx = begin(pool, user, id, scope).await?;
    let sql = match scope {
        Scope::Catalog => MARK_VIDEO,
        Scope::Podcast => MARK_SHOW,
    };
    let change = sqlx::query_as::<_, Change>(sql)
        .bind(user)
        .bind(id)
        .bind(finished)
        .bind(scope.name())
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or_default();
    tx.commit().await?;
    Ok(change)
}

const RESTORE_VIDEO:&str=concat!("WITH ",targets!(),", previous AS (
    SELECT s.* FROM jsonb_to_recordset($3) s(id uuid,ms bigint,done boolean,hidden boolean,stamp timestamptz)
    JOIN targets t ON t.id=s.id
), reset AS (
    DELETE FROM media_progress p USING previous s
      WHERE p.account_id=$1 AND p.item_id=s.id AND s.stamp IS NULL
      AND p.updated_at=$4 AND p.shelf_changed_at=$4 RETURNING 1
), restored AS (
    UPDATE media_progress p SET position=s.ms,finished=s.done,continue_hidden=s.hidden,
         updated_at=s.stamp,shelf_changed_at=statement_timestamp()
      FROM previous s WHERE p.account_id=$1 AND p.item_id=s.id AND s.stamp IS NOT NULL
      AND p.updated_at=$4 AND p.shelf_changed_at=$4 RETURNING 1
) SELECT (SELECT count(*) FROM reset)+(SELECT count(*) FROM restored)");

const RESTORE_SHOW: &str = "WITH restored AS (
    UPDATE listen_episode e SET position_ms=s.ms,finished=s.done,progress_at=s.stamp
      FROM jsonb_to_recordset($3) s(id uuid,ms bigint,done boolean,stamp timestamptz)
      JOIN listen_podcast p ON p.id=$2 AND p.account_id=$1
      WHERE e.id=s.id AND e.podcast_id=p.id AND e.progress_at=$4 RETURNING 1
) SELECT count(*) FROM restored";

async fn restore(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    scope: Scope,
    token: Uuid,
) -> Result<Json<Restored>, ApiError> {
    let mut tx = begin(pool, user, id, scope).await?;
    let prior = sqlx::query_as::<_, (serde_json::Value, chrono::DateTime<chrono::Utc>)>(
        "DELETE FROM progress_undo WHERE account_id=$1 AND target=$2 AND scope=$3 AND token=$4
          AND applied_at>now()-interval '10 minutes' RETURNING entries,applied_at",
    )
    .bind(user)
    .bind(id)
    .bind(scope.name())
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;
    let mut result = Restored::default();
    if let Some((entries, stamp)) = prior {
        let total = entries.as_array().ok_or_else(hidden)?.len() as u64;
        let sql = match scope {
            Scope::Catalog => RESTORE_VIDEO,
            Scope::Podcast => RESTORE_SHOW,
        };
        result.restored = sqlx::query_scalar::<_, i64>(sql)
            .bind(user)
            .bind(id)
            .bind(entries)
            .bind(stamp)
            .fetch_one(&mut *tx)
            .await? as u64;
        result.skipped = total.saturating_sub(result.restored);
    }
    tx.commit().await?;
    Ok(Json(result))
}

pub(super) async fn undo_catalog(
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

pub(super) async fn undo_show(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Undo>,
) -> Result<Json<Restored>, ApiError> {
    restore(&pool, session.user, id, Scope::Podcast, input.undo).await
}
