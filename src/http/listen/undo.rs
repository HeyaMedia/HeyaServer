use super::{Result, cache, store::owned_feed};
use sqlx::PgConnection;
use uuid::Uuid;

// The bulk caller holds the account row lock for both operations. The feed row
// keeps the original count even when later playback invalidates every episode.
pub(in crate::http) async fn bulk_mark(
    conn: &mut PgConnection,
    user: Uuid,
    show: Uuid,
    finished: bool,
    token: Uuid,
) -> Result<i64> {
    let state = owned_feed(&mut *conn, user, show).await?;
    let feed = cache::read(&state.feed_key)
        .await
        .ok_or_else(cache::unavailable)?
        .feed;
    let keys: Vec<_> = feed
        .episodes
        .into_iter()
        .map(|entry| entry.source_key)
        .collect();
    let changed = sqlx::query_scalar(
        "WITH changed AS (
            INSERT INTO podcast_state AS p(account_id,feed_key,feed_url,episode_key,played,updated_at,undo_token,undo_expires_at)
            SELECT $1,$2,$3,episode_key,$4,statement_timestamp(),$5,statement_timestamp()+interval '10 minutes'
            FROM unnest($6::text[]) AS e(episode_key)
            WHERE $4 OR EXISTS (SELECT FROM podcast_state s WHERE s.account_id=$1 AND s.feed_url=$3
                                 AND s.episode_key=e.episode_key)
            ORDER BY episode_key
            ON CONFLICT(account_id,feed_url,episode_key) DO UPDATE SET
              previous_position_ms=p.position_ms,previous_played=p.played,
              previous_updated_at=p.updated_at,previous_last_played_at=p.last_played_at,
              position_ms=0,played=excluded.played,updated_at=excluded.updated_at,
              undo_token=excluded.undo_token,undo_expires_at=excluded.undo_expires_at
            WHERE p.played<>$4 OR (NOT $4 AND p.position_ms>0)
            RETURNING 1
         ), totals AS (SELECT count(*)::integer AS total FROM changed)
         UPDATE podcast_state SET undo_token=$5,undo_expires_at=statement_timestamp()+interval '10 minutes',
             undo_total=totals.total
         FROM totals WHERE account_id=$1 AND feed_url=$3 AND episode_key IS NULL AND totals.total>0
         RETURNING totals.total::bigint",
    ).bind(user).bind(state.feed_key).bind(state.feed_url).bind(finished).bind(token).bind(keys)
     .fetch_optional(conn).await?;
    Ok(changed.unwrap_or_default())
}

pub(in crate::http) async fn bulk_restore(
    conn: &mut PgConnection,
    user: Uuid,
    show: Uuid,
    token: Uuid,
) -> Result<(i64, i64)> {
    let state = owned_feed(&mut *conn, user, show).await?;
    let previous: Option<i64> = sqlx::query_scalar(
        "SELECT undo_total::bigint FROM podcast_state WHERE account_id=$1 AND feed_url=$2
           AND episode_key IS NULL AND undo_token=$3 AND undo_expires_at>statement_timestamp()
           AND undo_total IS NOT NULL FOR UPDATE",
    )
    .bind(user)
    .bind(&state.feed_url)
    .bind(token)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(total) = previous else {
        return Ok((0, 0));
    };
    let restored = sqlx::query_scalar(
        "WITH removed AS (
            DELETE FROM podcast_state WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NOT NULL
              AND undo_token=$3 AND previous_updated_at IS NULL AND coalesce(cardinality(bookmark_offsets_ms),0)=0
            RETURNING 1
         ), restored AS (
            UPDATE podcast_state SET position_ms=coalesce(previous_position_ms,0),
              played=coalesce(previous_played,false),updated_at=coalesce(previous_updated_at,statement_timestamp()),
              last_played_at=previous_last_played_at,undo_token=NULL,undo_expires_at=NULL,undo_total=NULL,
              previous_position_ms=NULL,previous_played=NULL,previous_updated_at=NULL,previous_last_played_at=NULL
            WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NOT NULL AND undo_token=$3
              AND (previous_updated_at IS NOT NULL OR cardinality(bookmark_offsets_ms)>0)
            RETURNING 1
         ) SELECT (SELECT count(*) FROM removed)+(SELECT count(*) FROM restored)",
    ).bind(user).bind(&state.feed_url).bind(token).fetch_one(&mut *conn).await?;
    sqlx::query(
        "UPDATE podcast_state SET undo_token=NULL,undo_expires_at=NULL,undo_total=NULL
         WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NULL AND undo_token=$3",
    )
    .bind(user)
    .bind(state.feed_url)
    .bind(token)
    .execute(conn)
    .await?;
    Ok((restored, total))
}
