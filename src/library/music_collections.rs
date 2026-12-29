//! Keep the series of albums true, such as "Dream Dance Vol. 1" to 95. Triggers
//! note an artist in the collections queue when its albums change, and this
//! task looks at the albums of all artists of that name.
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod names;
mod sourced;

use names::{Album, Place};
pub use sourced::{Sourced, Volume, save as save_sourced};

const PAUSE: Duration = Duration::from_secs(5);
/// Changes taken at once.
const BATCH: i64 = 2000;
/// The address that clients read again after a change.
const ADDRESS: &str = "/v1/music/collections";
/// The names that a compilation of several artists is filed under.
const VARIOUS: [&str; 3] = ["variousartists", "various", "va"];
/// The folded name of an artist, as the index `entities_artist_name_key` has it.
const NAME_KEY: &str = "regexp_replace(lower(normalize(r.title, NFKC)), '[^[:alnum:]]', '', 'g')";

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    loop {
        let more = match pass(&pool).await {
            Ok(changes) => changes == BATCH,
            Err(error) => {
                tracing::warn!(%error, "could not look for series of albums");
                false
            }
        };
        if stop.is_cancelled() {
            return Ok(());
        }
        if !more {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(PAUSE) => {}
            }
        }
    }
}

/// Look at the artists of the oldest changes. Gives how many changes that were.
async fn pass(pool: &PgPool) -> sqlx::Result<i64> {
    let mut tx = pool.begin().await?;
    if !sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext('music_collections'))")
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(0);
    }
    let (changes, artists): (i64, Vec<Uuid>) = sqlx::query_as(
        "WITH due AS (DELETE FROM work WHERE queue='collections' AND ctid=ANY(ARRAY(
             SELECT ctid FROM work WHERE queue='collections' ORDER BY id LIMIT $1)) RETURNING artist_id)
         SELECT count(*),coalesce(array_agg(DISTINCT artist_id),'{}') FROM due",
    )
    .bind(BATCH)
    .fetch_one(&mut *tx)
    .await?;
    if changes == 0 {
        return Ok(0);
    }
    let changed = refresh(&mut tx, &artists).await?;
    if changed {
        tell(&mut tx, ADDRESS).await?;
    }
    tx.commit().await?;
    Ok(changes)
}

/// Every account that has music hears of it; what it sees is up to the page.
pub async fn tell(conn: &mut PgConnection, address: &str) -> sqlx::Result<()> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT a.account_id FROM library_access a
         JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL AND l.kind='music'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for account in accounts {
        crate::http::note_change(conn, Some(account), address).await?;
    }
    Ok(())
}

/// Whether an answer of the pages may be another one now.
async fn refresh(conn: &mut PgConnection, artists: &[Uuid]) -> sqlx::Result<bool> {
    sqlx::query("SET LOCAL jit=off").execute(&mut *conn).await?;
    // The names of these artists, and the names that their series were found
    // under, in case an artist has another name now.
    let mut keys: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {NAME_KEY} FROM entities r WHERE r.id=ANY($1) AND r.kind='artist'
            AND octet_length(r.title)<=2000
         UNION SELECT c.artist_key FROM entities b JOIN music_collection_albums a ON a.album_id=b.id
            JOIN collection_orders c ON c.category='series' AND c.id=a.collection_id
            WHERE b.parent_id=ANY($1) AND b.kind='album' AND c.artist_key IS NOT NULL"
    )))
    .bind(artists)
    .fetch_all(&mut *conn)
    .await?;
    if keys.iter().any(|key| VARIOUS.contains(&key.as_str())) {
        keys.extend(VARIOUS.map(String::from));
    }
    keys.retain(|key| !key.is_empty());
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return Ok(false);
    }
    let found: Vec<(String, String, Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT r.key,r.display_title,b.id,b.display_title
         FROM (SELECT id FROM libraries WHERE kind='music' AND removed_at IS NULL) l
         CROSS JOIN LATERAL (
             SELECT r.id,r.display_title,{NAME_KEY} AS key FROM entities r
             WHERE r.library_id=l.id AND r.kind='artist' AND r.available
               AND octet_length(r.title)<=2000 AND {NAME_KEY}=ANY($1) OFFSET 0) r
         JOIN entities b ON b.parent_id=r.id AND b.kind='album' AND b.available
         ORDER BY r.key,b.id"
    )))
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?;
    let mut of = BTreeMap::<String, (Option<String>, Vec<Album>)>::new();
    for (key, artist, id, title) in found {
        let several = VARIOUS.contains(&key.as_str());
        let key = if several { VARIOUS[0].into() } else { key };
        let artist = (!several).then_some(artist);
        of.entry(key)
            .or_insert_with(|| (artist, Vec::new()))
            .1
            .push(Album {
                id,
                title,
                songs: 0,
            });
    }
    // Only an artist with numbered titles can have a series.
    of.retain(|_, (_, albums)| albums.iter().filter(|a| names::numbered(&a.title)).count() > 2);
    let ids: Vec<Uuid> = of
        .values()
        .flat_map(|(_, a)| a.iter().map(|a| a.id))
        .collect();
    let songs: HashMap<Uuid, i64> = sqlx::query_as(
        "SELECT t.parent_id,count(*) FROM entities t
         WHERE t.parent_id=ANY($1) AND t.kind='track' AND t.available GROUP BY 1",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut kept = Vec::new();
    for (key, (artist, mut albums)) in of {
        for album in &mut albums {
            album.songs = songs.get(&album.id).copied().unwrap_or(0);
        }
        for series in names::series(&key, &albums) {
            kept.push(save(conn, &key, artist.as_deref(), &series).await?);
        }
    }
    // A series that a source knows keeps its places. The names give only what
    // the source lacks.
    let known: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM collection_orders
         WHERE category='series' AND musicbrainz_id IS NOT NULL AND artist_key=ANY($1) AND id<>ALL($2)
         UNION SELECT c.id FROM entities b JOIN music_collection_albums a ON a.album_id=b.id
            JOIN collection_orders c ON c.category='series' AND c.id=a.collection_id
            WHERE b.parent_id=ANY($3) AND b.kind='album' AND c.artist_key IS NULL",
    )
    .bind(&keys)
    .bind(&kept)
    .bind(artists)
    .fetch_all(&mut *conn)
    .await?;
    for id in known {
        let places = sourced::merge(sourced::frame(conn, id).await?, &[], &HashMap::new());
        write(conn, id, &places).await?;
        kept.push(id);
    }
    // Their own rows stay for the ID.
    let gone = sqlx::query(
        "DELETE FROM collection_slots p USING collection_orders c
         WHERE p.category='series' AND c.category='series' AND c.id=p.collection_id AND c.artist_key=ANY($1) AND c.id<>ALL($2)
           AND c.musicbrainz_id IS NULL",
    )
    .bind(&keys)
    .bind(&kept)
    .execute(&mut *conn)
    .await?;
    // A new year or another age limit of an album moves nothing here, and an
    // album that is gone took its row with it. So any change near a series counts.
    Ok(gone.rows_affected() > 0 || !kept.is_empty())
}

/// Write a series that was found by its names. Gives its ID.
async fn save(
    conn: &mut PgConnection,
    artist_key: &str,
    artist: Option<&str>,
    series: &names::Series,
) -> sqlx::Result<Uuid> {
    let (id, sourced): (Uuid, bool) = sqlx::query_as(
        "INSERT INTO collection_orders AS c(category,title,artist,artist_key,title_key) VALUES ('series',$1,$2,$3,$4)
         ON CONFLICT (artist_key,title_key) DO UPDATE SET artist=excluded.artist,
             title=CASE WHEN c.musicbrainz_id IS NULL THEN excluded.title ELSE c.title END
         WHERE c.category='series' RETURNING id,musicbrainz_id IS NOT NULL",
    )
    .bind(&series.title)
    .bind(artist)
    .bind(artist_key)
    .bind(&series.key)
    .fetch_one(&mut *conn)
    .await?;
    if sourced {
        let titles = sourced::titles(conn, &series.places).await?;
        let places = sourced::merge(sourced::frame(conn, id).await?, &series.places, &titles);
        write(conn, id, &places).await?;
    } else {
        write(conn, id, &series.places).await?;
    }
    Ok(id)
}

#[derive(sqlx::FromRow)]
struct Row {
    special: bool,
    position: Option<i32>,
    label: Option<String>,
    title: Option<String>,
    year: Option<i32>,
    record: Option<Uuid>,
    albums: Vec<Uuid>,
}

/// The places of a series as they are kept, in order.
async fn kept_places(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Vec<Place>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT p.special,p.volume_number AS position,p.label,p.title,p.year,p.musicbrainz_id AS record,
                ARRAY(SELECT a.album_id FROM music_collection_albums a
                      WHERE a.collection_id=p.collection_id AND a.place=p.place ORDER BY a.album_id) AS albums
         FROM collection_slots p WHERE p.category='series' AND p.collection_id=$1 ORDER BY p.place",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Place {
            special: row.special,
            position: row.position,
            label: row.label,
            title: row.title,
            year: row.year,
            record: row.record,
            albums: row.albums,
        })
        .collect())
}

/// Write the places of a series that are not there as they should be. Gives
/// whether anything changed.
async fn write(conn: &mut PgConnection, id: Uuid, places: &[Place]) -> sqlx::Result<bool> {
    if kept_places(conn, id).await? == places {
        return Ok(false);
    }
    sqlx::query("DELETE FROM collection_slots WHERE category='series' AND collection_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    for (place, number) in places.iter().zip(1..) {
        sqlx::query(
            "WITH p AS (INSERT INTO collection_slots(category,collection_id,place,special,volume_number,label,title,year,musicbrainz_id)
                 VALUES ('series',$1,$2,$3,$4,$5,$6,$7,$8))
             INSERT INTO music_collection_albums(collection_id,place,album_id)
             SELECT $1,$2,id FROM entities WHERE id=ANY($9)",
        )
        .bind(id)
        .bind(number)
        .bind(place.special)
        .bind(place.position)
        .bind(&place.label)
        .bind(&place.title)
        .bind(place.year)
        .bind(place.record)
        .bind(&place.albums)
        .execute(&mut *conn)
        .await?;
    }
    Ok(true)
}
