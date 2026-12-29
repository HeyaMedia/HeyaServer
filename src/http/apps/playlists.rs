//! The playlists of an account: its own, and those of others that it was added to.

use sqlx::PgPool;
use uuid::Uuid;

use crate::http::{ApiError, client::Session};

/// The most songs that a playlist of Heya holds.
pub const MOST: usize = 500;

#[derive(sqlx::FromRow)]
pub struct Playlist {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    /// Rules pick its songs.
    pub smart: bool,
    pub owner_name: String,
    /// The account may change it: its own, or one that is shared for that.
    pub may_change: bool,
    pub created_at: crate::Timestamp,
    pub updated_at: crate::Timestamp,
}

pub async fn find(
    pool: &PgPool,
    session: &Session,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<Playlist>> {
    sqlx::query_as(
        "SELECT l.id,coalesce(l.name,'') AS name,l.description,l.rules IS NOT NULL AS smart,
            l.updated_at,coalesce(uuid_extract_timestamp(l.id),l.updated_at) AS created_at,
            o.username AS owner_name,
            l.account_id=$1 OR m.may_change AS may_change
         FROM lists l JOIN accounts o ON o.id=l.account_id
         LEFT JOIN list_members m ON m.list_id=l.id AND m.account_id=$1
         WHERE l.origin='saved' AND (l.account_id=$1 OR m.list_id IS NOT NULL) AND l.type='playlist'
           AND ($2::uuid IS NULL OR l.id=$2)
         ORDER BY CASE WHEN l.account_id=$1 THEN l.pin_position ELSE m.pin_position END NULLS LAST,
            lower(l.name),l.id",
    )
    .bind(session.user)
    .bind(only)
    .fetch_all(pool)
    .await
}

/// The songs of a playlist that the account can open, in order.
pub async fn songs_of(
    pool: &PgPool,
    session: &Session,
    list: &Playlist,
) -> Result<Vec<Uuid>, ApiError> {
    if list.smart {
        return session.smart_songs(pool, list.id).await;
    }
    let ids = sqlx::query_scalar(
        "SELECT i.entity_id FROM list_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.origin='saved' AND i.list_id=$1 AND e.kind='track' AND e.available AND e.library_id=ANY($2)
         ORDER BY i.position",
    )
    .bind(list.id)
    .bind(&session.rights.libraries)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

#[derive(sqlx::FromRow)]
pub struct Songs {
    pub count: i64,
    pub duration_ms: i64,
    pub first_album: Option<Uuid>,
}

pub async fn sum(pool: &PgPool, session: &Session, songs: &[Uuid]) -> sqlx::Result<Songs> {
    sqlx::query_as(
        "SELECT count(*) AS count,coalesce(sum(e.duration_ms),0)::bigint AS duration_ms,
            (array_agg(e.parent_id ORDER BY w.place))[1] AS first_album
         FROM unnest($1::uuid[]) WITH ORDINALITY w(id,place) JOIN entities e ON e.id=w.id
         WHERE e.kind='track' AND e.available AND e.library_id=ANY($2)",
    )
    .bind(songs)
    .bind(&session.rights.libraries)
    .fetch_one(pool)
    .await
}
