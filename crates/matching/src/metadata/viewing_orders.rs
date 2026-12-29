//! Collections across libraries, with the orders in which to watch them. The
//! metadata service has the list of titles. A collection's items are those that
//! any video library has, and follow the matching.
use anyhow::Result;
use heya_metadata_client::{
    Client, Read,
    api::{OrderedCollection, OrderedKind, OrderedTitle, ViewingOrder, ViewingOrders},
};
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use uuid::Uuid;

/// The change feed names a collection that changed, but not a new one.
const ASK: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(600);
/// Titles come and go with the libraries and their matching.
const FOLLOW: Duration = Duration::from_secs(60);
const KEY: &str = "heya:collection:";

static CHANGED: Notify = Notify::const_new();

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut etag = None;
    let mut ask = Instant::now();
    loop {
        if ask <= Instant::now() {
            let wait = match read(pool, client, &mut etag).await {
                Ok(()) => ASK,
                Err(error) => {
                    tracing::warn!(target: "heya::metadata::viewing_orders", %error, "could not read the viewing orders");
                    RETRY
                }
            };
            ask = Instant::now() + wait;
        }
        if let Err(error) = follow(pool).await {
            tracing::warn!(target: "heya::metadata::viewing_orders", %error, "could not update the collections across libraries");
        }
        tokio::select! {
            () = CHANGED.notified() => ask = Instant::now(),
            () = tokio::time::sleep(FOLLOW) => {}
        }
    }
}

/// Read the orders again when the feed names one of their collections.
pub(super) async fn changed(pool: &PgPool, records: &[Uuid]) -> sqlx::Result<()> {
    let keys: Vec<_> = records.iter().map(key).collect();
    let ours: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM lists WHERE origin='saved' AND type='collection' AND collection_key=ANY($1))",
    )
    .bind(keys)
    .fetch_one(pool)
    .await?;
    if ours {
        CHANGED.notify_one();
    }
    Ok(())
}

fn key(record: &Uuid) -> String {
    format!("{KEY}{record}")
}

async fn read(pool: &PgPool, client: &Client, etag: &mut Option<String>) -> Result<()> {
    let Read::Found {
        value, etag: tag, ..
    } = client.viewing_orders(etag.as_deref()).await?
    else {
        return Ok(());
    };
    store(pool, &value).await?;
    *etag = Some(tag);
    Ok(())
}

async fn store(pool: &PgPool, value: &ViewingOrders) -> Result<()> {
    for collection in &value.collections {
        let stored = stored(pool, &key(&collection.id)).await?;
        if stored.as_ref() != Some(&(collection.name.clone(), collection.orders.clone())) {
            write(pool, collection).await?;
            tracing::info!(target: "heya::metadata::viewing_orders", collection=%collection.name, orders=collection.orders.len(),
                "viewing orders updated");
        }
    }
    // An empty answer is a service that has not read its sources yet.
    if !value.collections.is_empty() {
        let keys: Vec<_> = value.collections.iter().map(|c| key(&c.id)).collect();
        sqlx::query(
            "DELETE FROM lists WHERE origin='saved' AND type='collection' AND starts_with(collection_key,$1)
             AND collection_key<>ALL($2)",
        )
        .bind(KEY)
        .bind(keys)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    collection: String,
    name: String,
    description: Option<String>,
    record: Option<Uuid>,
    kind: Option<String>,
    title: Option<String>,
    year: Option<i32>,
    first_episode: Option<i32>,
    last_episode: Option<i32>,
}

/// What is stored of a collection, as the service would send it.
async fn stored(pool: &PgPool, key: &str) -> sqlx::Result<Option<(String, Vec<ViewingOrder>)>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT coalesce(l.name,'') AS collection,o.name,o.description,i.record,i.kind,i.title,
                i.year,i.first_episode,i.last_episode
         FROM lists l JOIN collection_orders o ON l.origin='saved' AND o.category='viewing' AND o.list_id=l.id
         LEFT JOIN collection_slots i ON i.category='viewing' AND i.view_order_id=o.id
         WHERE l.type='collection' AND l.collection_key=$1 ORDER BY o.position,i.position",
    )
    .bind(key)
    .fetch_all(pool)
    .await?;
    let Some(name) = rows.first().map(|row| row.collection.clone()) else {
        return Ok(None);
    };
    let mut orders: Vec<ViewingOrder> = Vec::new();
    for row in rows {
        if orders.last().is_none_or(|order| order.name != row.name) {
            orders.push(ViewingOrder {
                name: row.name,
                description: row.description,
                items: Vec::new(),
            });
        }
        let (Some(id), Some(kind), Some(title), Some(order)) =
            (row.record, row.kind, row.title, orders.last_mut())
        else {
            continue;
        };
        order.items.push(OrderedTitle {
            id,
            kind: match kind.as_str() {
                "movie" => OrderedKind::Movie,
                "show" => OrderedKind::Show,
                _ => OrderedKind::Season,
            },
            title,
            year: row.year,
            first_episode: row.first_episode,
            last_episode: row.last_episode,
        });
    }
    Ok(Some((name, orders)))
}

async fn write(pool: &PgPool, collection: &OrderedCollection) -> Result<()> {
    let mut tx = pool.begin().await?;
    let list: Uuid = sqlx::query_scalar(
        "INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name,collection_key) VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,$1,'collection',$2,$3)
         ON CONFLICT (collection_key) WHERE origin='saved' AND type='collection' DO UPDATE SET name=excluded.name
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(&collection.name)
    .bind(key(&collection.id))
    .fetch_one(&mut *tx)
    .await?;
    // An order keeps its ID: playback names it.
    let names: Vec<_> = collection.orders.iter().map(|order| &order.name).collect();
    sqlx::query(
        "DELETE FROM collection_orders WHERE category='viewing' AND list_id=$1 AND name<>ALL($2)",
    )
    .bind(list)
    .bind(names)
    .execute(&mut *tx)
    .await?;
    for (position, order) in collection.orders.iter().enumerate() {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO collection_orders(category,list_id,position,name,description) VALUES('viewing',$1,$2,$3,$4)
             ON CONFLICT (list_id,name) DO UPDATE
                SET position=excluded.position,description=excluded.description
             RETURNING id",
        )
        .bind(list)
        .bind(i32::try_from(position)?)
        .bind(&order.name)
        .bind(&order.description)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM collection_slots WHERE category='viewing' AND view_order_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let items = &order.items;
        let kinds: Vec<_> = items
            .iter()
            .map(|item| match item.kind {
                OrderedKind::Movie => "movie",
                OrderedKind::Show => "show",
                OrderedKind::Season => "season",
            })
            .collect();
        sqlx::query(
            "INSERT INTO collection_slots(category,view_order_id,position,record,kind,title,year,first_episode,last_episode)
             SELECT 'viewing',$1,n-1,r,k,t,y,f,z FROM unnest($2::uuid[],$3::text[],$4::text[],$5::int[],$6::int[],$7::int[])
             WITH ORDINALITY x(r,k,t,y,f,z,n)",
        )
        .bind(id)
        .bind(items.iter().map(|item| item.id).collect::<Vec<_>>())
        .bind(kinds)
        .bind(items.iter().map(|item| item.title.as_str()).collect::<Vec<_>>())
        .bind(items.iter().map(|item| item.year).collect::<Vec<_>>())
        .bind(items.iter().map(|item| item.first_episode).collect::<Vec<_>>())
        .bind(items.iter().map(|item| item.last_episode).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Put the movies and shows of all video libraries into their collections, in
/// the default order. A season brings its show.
async fn follow(pool: &PgPool) -> sqlx::Result<()> {
    let lists: Vec<(Uuid, Vec<Uuid>)> = sqlx::query_as(
        "WITH held AS (
            SELECT o.list_id,o.position AS chosen,i.position,
                   CASE e.kind WHEN 'season' THEN e.parent_id ELSE e.id END AS entity
            FROM collection_orders o JOIN collection_slots i ON o.category='viewing' AND i.category='viewing' AND i.view_order_id=o.id
            JOIN entity_metadata m ON m.provider_entity_key=i.record AND m.match_state='ready'
            JOIN entities e ON e.id=m.entity_id AND e.available
              AND e.kind=CASE i.kind WHEN 'show' THEN 'series' ELSE i.kind END
            WHERE e.library_id IN (SELECT id FROM libraries WHERE removed_at IS NULL)
         ), first AS (
            SELECT DISTINCT ON (list_id,entity) list_id,entity,chosen,position FROM held
            ORDER BY list_id,entity,chosen,position
         ), wanted AS (
            SELECT list_id,array_agg(entity ORDER BY chosen,position,entity) AS entities
            FROM first GROUP BY list_id
         )
         SELECT l.id,coalesce(w.entities,'{}') FROM (SELECT * FROM lists WHERE origin='saved') l LEFT JOIN wanted w ON w.list_id=l.id
         WHERE EXISTS(SELECT FROM collection_orders o WHERE o.category='viewing' AND o.list_id=l.id)
           AND ARRAY(SELECT i.entity_id FROM list_items i WHERE i.origin='saved' AND i.list_id=l.id ORDER BY i.position)
               IS DISTINCT FROM coalesce(w.entities,'{}')",
    )
    .fetch_all(pool)
    .await?;
    for (list, entities) in lists {
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM list_items WHERE origin='saved' AND list_id=$1")
            .bind(list)
            .execute(&mut *tx)
            .await?;
        // An item can go while its collection is written.
        sqlx::query(
            "INSERT INTO list_items(origin,id,queue_removed,queue_shuffle_added,queue_dj_added,list_id,entity_id,position)
             SELECT 'saved',uuidv7(),false,false,false,$1,e.id,x.n-1 FROM unnest($2::uuid[]) WITH ORDINALITY x(id,n)
             JOIN entities e ON e.id=x.id",
        )
        .bind(list)
        .bind(entities)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}
