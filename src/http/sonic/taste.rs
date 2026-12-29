//! Thumbs on whole albums and artists. A thumbs down keeps their songs out of
//! everything that picks music by itself. Playing by hand is not affected. A
//! thumbs up is a taste signal for their songs.
//!
//! An artist covers their albums and every song that names them as performer or
//! guest. A mark also covers the other library copies of the artist or album.

use sqlx::PgPool;
use uuid::Uuid;

/// The IDs of the artists, albums and songs under account `$1`'s marks of one
/// list type, as a subquery.
macro_rules! marked {
    ($type:literal) => {
        concat!(
            "(WITH named AS (
                SELECT e.id,e.kind FROM lists l JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id=l.id
                JOIN entities e ON e.id=li.entity_id AND e.kind IN ('artist','album')
                WHERE l.account_id=$1 AND l.type='",
            $type,
            "'
             ), copies AS (
                SELECT id,kind FROM named
                UNION SELECT e.id,e.kind FROM named n
                JOIN entity_metadata m ON m.entity_id=n.id AND m.match_state='ready'
                JOIN entity_metadata o ON o.provider_entity_key=m.provider_entity_key
                    AND o.match_state='ready'
                JOIN entities e ON e.id=o.entity_id AND e.kind=n.kind
             ), records AS (
                SELECT id FROM copies WHERE kind='album'
                UNION SELECT a.id FROM copies c
                    JOIN entities a ON a.parent_id=c.id AND a.kind='album' WHERE c.kind='artist'
                UNION SELECT mc.entity_id FROM copies c
                    JOIN music_contributors mc ON mc.artist_id=c.id
                        AND mc.role IN ('performer','featured')
                    JOIN entities a ON a.id=mc.entity_id AND a.kind='album' WHERE c.kind='artist'
             )
             SELECT id FROM copies
             UNION SELECT id FROM records
             UNION SELECT t.id FROM records r
                JOIN entities t ON t.parent_id=r.id AND t.kind='track'
             UNION SELECT mc.entity_id FROM copies c
                JOIN music_contributors mc ON mc.artist_id=c.id
                    AND mc.role IN ('performer','featured') WHERE c.kind='artist')"
        )
    };
}

/// What the account's thumbs down on artists and albums covers. Queries built
/// at run time bind this list.
pub async fn shunned(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(concat!(
        "SELECT id FROM ",
        marked!("disliked"),
        " shunned(id)"
    ))
    .bind(user)
    .fetch_all(pool)
    .await
}
