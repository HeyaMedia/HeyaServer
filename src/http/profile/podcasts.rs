use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ApiError, hidden, invalid};
use crate::http::listen::{EpisodeRef, episode_id, podcast_id};

pub(super) async fn subscriptions(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Vec<(Uuid, String, Value)>, ApiError> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT feed_key FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL AND subscribed",
    ).bind(user).fetch_all(conn).await?;
    Ok(keys
        .into_iter()
        .map(|key| {
            let id = podcast_id(&key);
            (id, id.to_string(), json!(true))
        })
        .collect())
}

pub(super) async fn set_subscription(
    conn: &mut PgConnection,
    user: Uuid,
    key: &str,
    value: bool,
) -> Result<bool, ApiError> {
    let id = Uuid::parse_str(key).map_err(|_| invalid())?;
    let feeds: Vec<(String, String)> = sqlx::query_as(
        "SELECT feed_key,feed_url FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL",
    )
    .bind(user)
    .fetch_all(&mut *conn)
    .await?;
    let Some((_, url)) = feeds.into_iter().find(|(key, _)| podcast_id(key) == id) else {
        return if value { Err(hidden()) } else { Ok(false) };
    };
    let count = sqlx::query(
        "UPDATE podcast_state SET subscribed=$3,updated_at=clock_timestamp(),
             followed_at=CASE WHEN $3 THEN clock_timestamp() END
         WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NULL AND subscribed<>$3",
    )
    .bind(user)
    .bind(url)
    .bind(value)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(count > 0)
}

pub(super) async fn audio_mark(
    conn: &mut PgConnection,
    user: Uuid,
    episode: &EpisodeRef,
    offset: i64,
    note: Option<&str>,
) -> Result<bool, ApiError> {
    #[expect(
        clippy::type_complexity,
        reason = "Both bookmark columns can be null even when the episode has a row."
    )]
    let old: Option<(Option<Vec<i64>>, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT bookmark_offsets_ms,bookmark_notes FROM podcast_state
         WHERE account_id=$1 AND feed_url=$2 AND episode_key=$3 FOR UPDATE",
    )
    .bind(user)
    .bind(&episode.feed_url)
    .bind(&episode.episode_key)
    .fetch_optional(&mut *conn)
    .await?;
    let mut marks: BTreeMap<_, _> = old
        .and_then(|(offsets, notes)| Some(offsets?.into_iter().zip(notes?).collect()))
        .unwrap_or_default();
    let changed = match note {
        Some(note) => marks.insert(offset, note.to_owned()).as_deref() != Some(note),
        None => marks.remove(&offset).is_some(),
    };
    if !changed {
        return Ok(false);
    }
    let (offsets, notes): (Vec<_>, Vec<_>) = marks.into_iter().unzip();
    sqlx::query(
        "INSERT INTO podcast_state AS state (account_id,feed_key,feed_url,episode_key,bookmark_offsets_ms,bookmark_notes)
         SELECT $1,$2,$3,$4,$5,$6 WHERE EXISTS (SELECT FROM podcast_state f
             WHERE f.account_id=$1 AND f.feed_key=$2 AND f.feed_url=$3 AND f.episode_key IS NULL)
         ON CONFLICT (account_id,feed_url,episode_key) DO UPDATE SET
             bookmark_offsets_ms=excluded.bookmark_offsets_ms,bookmark_notes=excluded.bookmark_notes",
    ).bind(user).bind(&episode.feed_key).bind(&episode.feed_url).bind(&episode.episode_key)
        .bind(offsets).bind(notes).execute(conn).await?;
    Ok(true)
}

pub(super) async fn bookmarks(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Vec<(Uuid, String, Value)>, ApiError> {
    let rows: Vec<(String, String, Vec<i64>, Vec<String>)> = sqlx::query_as(
        "SELECT p.feed_key,p.episode_key,p.bookmark_offsets_ms,p.bookmark_notes FROM podcast_state p
         JOIN podcast_state f ON f.account_id=p.account_id AND f.feed_url=p.feed_url AND f.episode_key IS NULL
         WHERE p.account_id=$1 AND cardinality(p.bookmark_offsets_ms)>0
         ORDER BY p.feed_key,p.episode_key",
    ).bind(user).fetch_all(&mut *conn).await?;
    let mut entries = Vec::new();
    for (feed, episode, offsets, notes) in rows {
        let parent = podcast_id(&feed);
        let item = episode_id(&feed, &episode);
        for (offset, title) in offsets.into_iter().zip(notes) {
            let cursor = Uuid::from_u128(entries.len() as u128 + 1);
            entries.push((
                cursor,
                format!("{item}@{offset}"),
                json!({"parent": parent, "item": item, "at": offset, "title": title}),
            ));
        }
    }
    Ok(entries)
}
