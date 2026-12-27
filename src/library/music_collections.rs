//! Keep the series of albums true, such as "Dream Dance Vol. 1" to 95. Triggers
//! note an artist in `music_collections_due` when its albums change, and this
//! task looks at the albums of all artists of that name.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod names;

use names::{Album, Series};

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
        "WITH due AS (DELETE FROM music_collections_due WHERE id IN (
             SELECT id FROM music_collections_due ORDER BY id LIMIT $1) RETURNING artist_id)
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
        tell(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(changes)
}

/// Every account that has music hears of it; what it sees is up to the page.
async fn tell(conn: &mut PgConnection) -> sqlx::Result<()> {
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT a.account_id FROM library_access a
         JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL AND l.kind='music'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for account in accounts {
        crate::http::note_change(conn, Some(account), ADDRESS).await?;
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
            JOIN music_collections c ON c.id=a.collection_id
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
    // Their own rows stay for the ID.
    let gone = sqlx::query(
        "DELETE FROM music_collection_places p USING music_collections c
         WHERE c.id=p.collection_id AND c.artist_key=ANY($1) AND c.id<>ALL($2)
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

type Row = (i32, bool, Option<i32>, Option<String>, Vec<Uuid>);

/// Write a series that is not there as it should be. Gives its ID.
async fn save(
    conn: &mut PgConnection,
    artist_key: &str,
    artist: Option<&str>,
    series: &Series,
) -> sqlx::Result<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO music_collections AS c (title,artist,artist_key,title_key) VALUES ($1,$2,$3,$4)
         ON CONFLICT (artist_key,title_key) DO UPDATE SET title=excluded.title,artist=excluded.artist
         RETURNING id",
    )
    .bind(&series.title)
    .bind(artist)
    .bind(artist_key)
    .bind(&series.key)
    .fetch_one(&mut *conn)
    .await?;
    let before: Vec<Row> = sqlx::query_as(
        "SELECT p.place,p.special,p.position,p.label,
                ARRAY(SELECT a.album_id FROM music_collection_albums a
                      WHERE a.collection_id=p.collection_id AND a.place=p.place ORDER BY a.album_id)
         FROM music_collection_places p WHERE p.collection_id=$1 ORDER BY p.place",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let mut seen = HashSet::new();
    let now: Vec<Row> = series
        .places
        .iter()
        .zip(1..)
        .map(|(p, place)| {
            let albums = p.albums.iter().copied().filter(|id| seen.insert(*id));
            (
                place,
                p.special,
                p.position,
                p.label.clone(),
                albums.collect(),
            )
        })
        .collect();
    if before == now {
        return Ok(id);
    }
    sqlx::query("DELETE FROM music_collection_places WHERE collection_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    for (place, special, position, label, albums) in now {
        sqlx::query(
            "WITH p AS (INSERT INTO music_collection_places(collection_id,place,special,position,label)
                 VALUES ($1,$2,$3,$4,$5))
             INSERT INTO music_collection_albums(collection_id,place,album_id)
             SELECT $1,$2,unnest($6::uuid[])",
        )
        .bind(id)
        .bind(place)
        .bind(special)
        .bind(position)
        .bind(label)
        .bind(albums)
        .execute(&mut *conn)
        .await?;
    }
    Ok(id)
}
