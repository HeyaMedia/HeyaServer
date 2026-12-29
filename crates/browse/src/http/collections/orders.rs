//! The orders in which to watch a collection, against an account's libraries.
use axum::{
    Json,
    extract::{Path, State},
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Key, Session, hidden};
use crate::http::client::preview_url;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "CollectionOrders")]
pub(super) struct Orders {
    name: String,
    /// The first order is the default. Empty for a collection without viewing
    /// orders, which is watched by release date.
    orders: Vec<Order>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "CollectionOrder")]
struct Order {
    /// Play in this order with the context `{"kind":"collection","id":…}`.
    id: Uuid,
    /// Unique in the collection, such as `Release order`.
    name: String,
    description: Option<String>,
    /// In watching order, with the titles that no library has.
    items: Vec<Entry>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "CollectionOrderItem")]
struct Entry {
    #[serde(skip)]
    order_id: Uuid,
    #[serde(skip)]
    record: Option<Uuid>,
    /// `movie`, `show` or `season`.
    kind: String,
    title: String,
    /// The two parts of a season's `title`: the show and the number.
    show_title: Option<String>,
    season_number: Option<i32>,
    year: Option<i32>,
    /// Only these episodes of the season. No last episode means the rest of it.
    first_episode: Option<i32>,
    last_episode: Option<i32>,
    /// The movie, show or season in the libraries. Missing when none has it.
    item_id: Option<Uuid>,
    /// The movie or show to open and to take the picture from.
    title_id: Option<Uuid>,
    /// The season's own poster, as a sized preview of this server.
    #[serde(skip_serializing_if = "Option::is_none")]
    poster: Option<String>,
    /// What to play next: the movie, or the first episode that is not finished.
    play_id: Option<Uuid>,
    /// Movies or episodes of this entry in the libraries, and the finished ones.
    parts: i64,
    watched: i64,
    /// Their length together. Null when no library has one.
    duration_ms: Option<i64>,
}

pub(super) async fn orders(
    session: Session,
    State(pool): State<PgPool>,
    Path(Key { key }): Path<Key>,
) -> Result<Json<Orders>, ApiError> {
    if key.len() > 256 {
        return Err(hidden());
    }
    // A collection exists for those who can see one of its titles.
    let found: Option<(Uuid, String)> = sqlx::query_as(concat!(
        "SELECT c.id,coalesce(c.name,'') FROM lists c
         WHERE c.origin='saved' AND c.type='collection' AND coalesce(c.collection_key,c.id::text)=$2 AND EXISTS(
            SELECT FROM list_items i JOIN entities e ON i.origin='saved' AND e.id=i.entity_id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE i.list_id=c.id",
        crate::rights::age_open!("e", "$1"),
        ")"
    ))
    .bind(session.user)
    .bind(&key)
    .fetch_optional(&pool)
    .await?;
    let Some((list, name)) = found else {
        return Err(hidden());
    };
    let heads: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT id,name,description FROM collection_orders WHERE category='viewing' AND list_id=$1 ORDER BY position",
    )
    .bind(list)
    .fetch_all(&pool)
    .await?;
    // The same title can be in two libraries: the one that was started counts.
    let mut entries: Vec<Entry> = sqlx::query_as(concat!(
        "WITH held AS (
            SELECT i.view_order_id AS order_id,i.position,e.id,
                   CASE e.kind WHEN 'season' THEN e.parent_id ELSE e.id END AS title_id,p.*
            FROM collection_orders o JOIN collection_slots i ON o.category='viewing' AND i.category='viewing' AND i.view_order_id=o.id AND o.list_id=$2
            JOIN entity_metadata m ON m.provider_entity_key=i.record AND m.match_state='ready'
            JOIN entities e ON e.id=m.entity_id AND e.available
              AND e.kind=CASE i.kind WHEN 'show' THEN 'series' ELSE i.kind END
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            CROSS JOIN LATERAL (
                SELECT count(*) AS parts,sum(x.duration_ms)::bigint AS duration_ms,count(*) FILTER (WHERE x.finished) AS watched,
                       coalesce((array_agg(x.id ORDER BY x.season,x.episode,x.id)
                                   FILTER (WHERE NOT x.finished))[1],
                                (array_agg(x.id ORDER BY x.season,x.episode,x.id))[1]) AS play_id
                FROM (
                    SELECT e.id,0 AS season,0 AS episode,coalesce(s.finished,false) AS finished,
                           e.duration_ms
                    FROM (SELECT) one
                    LEFT JOIN account_items s ON s.position_unit IS NOT NULL AND s.account_id=$1 AND s.entity_id=e.id
                    WHERE e.kind='movie'
                    UNION ALL
                    SELECT v.id,n.season_number,t.episode_number,coalesce(s.finished,false),
                           v.duration_ms
                    FROM entities c JOIN entity_specs n ON n.kind='season' AND n.id=c.id
                    JOIN entities v ON v.parent_id=c.id AND v.kind='episode' AND v.available
                    JOIN entity_specs t ON t.kind='episode' AND t.id=v.id
                    LEFT JOIN account_items s ON s.position_unit IS NOT NULL AND s.account_id=$1 AND s.entity_id=v.id
                    WHERE (e.kind='season' AND c.id=e.id
                           OR e.kind='series' AND c.parent_id=e.id AND n.season_number<>0)
                      AND t.episode_number>=coalesce(i.first_episode,t.episode_number)
                      AND t.episode_number<=coalesce(i.last_episode,t.episode_number)
                ) x
            ) p
            WHERE true",
        crate::rights::age_open!("e", "$1"),
        "), best AS (
            SELECT DISTINCT ON (order_id,position) * FROM held
            WHERE parts>0 ORDER BY order_id,position,watched DESC,parts DESC,id
         )
         SELECT i.view_order_id AS order_id,i.record,i.kind,i.title,s.part[1] AS show_title,
                s.part[2]::integer AS season_number,i.year,i.first_episode,i.last_episode,
                b.id AS item_id,b.title_id,b.play_id,
                CASE WHEN i.kind='season' THEN (SELECT d.value FROM entity_fields d
                    WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='artwork_poster'
                    ORDER BY d.ordinal DESC LIMIT 1) END AS poster,
                coalesce(b.parts,0) AS parts,coalesce(b.watched,0) AS watched,
                b.duration_ms
         FROM collection_orders o JOIN collection_slots i ON o.category='viewing' AND i.category='viewing' AND i.view_order_id=o.id
         LEFT JOIN best b ON b.order_id=i.view_order_id AND b.position=i.position
         LEFT JOIN LATERAL regexp_match(i.title,'^(.+): Season ([0-9]{1,6})$') s(part)
             ON i.kind='season'
         WHERE o.list_id=$2
         ORDER BY o.position,i.position",
    ))
    .bind(session.user)
    .bind(list)
    .fetch_all(&pool)
    .await?;
    // An order names titles that no library has to hold. The name of one that
    // the age limit keeps back is left out whole.
    if session.rights.age.max_age.is_some() {
        let titles: Vec<_> = entries
            .iter()
            .map(|entry| {
                let mut title = crate::rights::Named::default();
                title.record = entry.record;
                title
            })
            .collect();
        let mut back = session
            .rights
            .age
            .keeps_back(&pool, &titles)
            .await?
            .into_iter();
        entries.retain(|entry| {
            let back = back.next() == Some(true);
            entry.item_id.is_some() || !back
        });
    }
    for entry in &mut entries {
        entry.poster = entry
            .item_id
            .zip(entry.poster.take())
            .map(|(id, source)| preview_url(id, "poster", 320, &source));
    }
    let orders = heads
        .into_iter()
        .map(|(id, name, description)| Order {
            id,
            name,
            description,
            items: entries
                .extract_if(.., |entry| entry.order_id == id)
                .collect(),
        })
        .collect();
    Ok(Json(Orders { name, orders }))
}
