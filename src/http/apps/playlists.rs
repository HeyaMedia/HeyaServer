//! The playlists of an account: its own, and those of others that it was added to.

use sqlx::PgPool;
use uuid::Uuid;

use crate::http::{ApiError, client::Session};

/// The most songs that a playlist of Heya holds.
pub(in crate::http) const MOST: usize = 500;

#[derive(sqlx::FromRow)]
pub(in crate::http) struct Playlist {
    pub(in crate::http) id: Uuid,
    pub(in crate::http) name: String,
    pub(in crate::http) description: Option<String>,
    /// Rules pick its songs.
    pub(in crate::http) smart: bool,
    pub(in crate::http) owner_name: String,
    /// The account may change it: its own, or one that is shared for that.
    pub(in crate::http) may_change: bool,
    pub(in crate::http) created_at: crate::Timestamp,
    pub(in crate::http) updated_at: crate::Timestamp,
}

pub(in crate::http) async fn find(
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
         WHERE (l.account_id=$1 OR m.list_id IS NOT NULL) AND l.type='playlist'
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
pub(in crate::http) async fn songs_of(
    pool: &PgPool,
    session: &Session,
    list: &Playlist,
) -> Result<Vec<Uuid>, ApiError> {
    if list.smart {
        return Ok(session.smart_songs(pool, list.id).await?);
    }
    let ids = sqlx::query_scalar(
        "SELECT i.entity_id FROM list_items i JOIN entities e ON e.id=i.entity_id
         WHERE i.list_id=$1 AND e.kind='track' AND e.available AND e.library_id=ANY($2)
         ORDER BY i.position",
    )
    .bind(list.id)
    .bind(&session.rights.libraries)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

#[derive(sqlx::FromRow)]
pub(in crate::http) struct Songs {
    pub(in crate::http) count: i64,
    pub(in crate::http) duration_ms: i64,
    pub(in crate::http) first_album: Option<Uuid>,
}

pub(in crate::http) async fn sum(
    pool: &PgPool,
    session: &Session,
    songs: &[Uuid],
) -> sqlx::Result<Songs> {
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
