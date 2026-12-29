//! Series of albums, such as "Dream Dance Vol. 1" to 95, against what an
//! account may see. `library::music_collections` finds them.
use std::collections::HashMap;

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, State},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Session, hidden, protected},
};

/// Covers on the tile of a collection.
const COVERS: usize = 4;

/// A place whose albums are in a library, but not for this account. It is no
/// missing volume, and its name stays untold.
macro_rules! closed {
    () => {
        concat!(
            "(EXISTS(SELECT FROM music_collection_albums a JOIN entities b ON b.id=a.album_id AND b.available
                     WHERE a.collection_id=p.collection_id AND a.place=p.place)
              AND NOT EXISTS(SELECT FROM music_collection_albums a
                     JOIN entities b ON b.id=a.album_id AND b.available
                     JOIN libraries l ON l.id=b.library_id AND l.removed_at IS NULL
                     JOIN library_access x ON x.library_id=l.id AND x.account_id=$1
                     WHERE a.collection_id=p.collection_id AND a.place=p.place",
            crate::rights::age_open!("b", "$1"),
            "))"
        )
    };
}
pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/music/collections",
            get_with(collections, |op| {
                protected(op)
                    .id("musicCollections")
                    .tag("Music")
                    .summary(
                        "Read the series of albums that this account can see, the largest first",
                    )
                    .response::<200, Json<Collections>>()
            }),
        )
        .api_route(
            "/v1/music/collections/{id}",
            get_with(collection, |op| {
                protected(op)
                    .id("musicCollection")
                    .tag("Music")
                    .summary("Read a series of albums with its volumes in order")
                    .response::<200, Json<Collection>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicCollections")]
struct Collections {
    collections: Vec<Summary>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicCollectionSummary")]
struct Summary {
    /// Stays the same when albums come and go.
    id: Uuid,
    title: String,
    /// Null for a series by several artists.
    artist: Option<String>,
    /// Volumes in the libraries. Special editions count only in a series that
    /// has nothing else.
    owned: usize,
    /// Volumes that there are. Null when no source tells.
    total: Option<usize>,
    first_year: Option<i32>,
    last_year: Option<i32>,
    /// Up to four albums for the picture, spread over the series.
    covers: Vec<Uuid>,
    songs: i64,
    duration_ms: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicCollection")]
struct Collection {
    #[serde(flatten)]
    summary: Summary,
    shelves: Vec<Shelf>,
}

#[derive(Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MusicCollectionShelfKind")]
enum Kind {
    Main,
    Special,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicCollectionShelf")]
struct Shelf {
    kind: Kind,
    title: Option<String>,
    entries: Vec<Entry>,
}

/// A volume. The fields of the album are null when no library has it.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicCollectionEntry")]
struct Entry {
    position: Option<i32>,
    /// Such as `Vol. 12`.
    label: Option<String>,
    title: String,
    year: Option<i32>,
    album_id: Option<Uuid>,
    artist_id: Option<Uuid>,
    artist: Option<String>,
    songs: Option<i64>,
    /// The name of the album in the language of its library, or else in Latin
    /// letters, when its title is in another script.
    known_as: Option<String>,
    /// Further albums that are the same volume.
    editions: Vec<Uuid>,
}

/// One place in a series with the albums that an account may see. The first is
/// the edition that the page shows.
pub(crate) struct Volume {
    pub year: Option<i32>,
    pub special: bool,
    pub albums: Vec<Uuid>,
}

/// An album in its place.
#[derive(sqlx::FromRow)]
struct Row {
    collection_id: Uuid,
    place: i32,
    special: bool,
    position: Option<i32>,
    label: Option<String>,
    year: Option<i32>,
    album_id: Uuid,
    title: String,
    artist_id: Uuid,
    artist: String,
    songs: i64,
    duration_ms: i64,
    cover: bool,
}

/// The albums of one collection or of all, in order. The editions of a volume
/// follow each other, the one with the most songs first.
async fn albums(
    conn: &mut PgConnection,
    user: Uuid,
    collection: Option<Uuid>,
) -> sqlx::Result<Vec<Row>> {
    sqlx::query_as(concat!(
        "SELECT p.collection_id,p.place,p.special,p.volume_number AS position,p.label,
                coalesce(p.year,extract(year FROM b.release_date)::integer,b.year) AS year,
                b.id AS album_id,b.display_title AS title,r.id AS artist_id,r.display_title AS artist,
                s.songs,s.duration_ms,EXISTS(SELECT FROM entity_fields d
                    WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='artwork_cover' OFFSET 0) AS cover
         FROM collection_slots p
         JOIN music_collection_albums a ON p.category='series' AND a.collection_id=p.collection_id AND a.place=p.place
         JOIN entities b ON b.id=a.album_id AND b.available
         JOIN libraries l ON l.id=b.library_id AND l.removed_at IS NULL
         JOIN library_access x ON x.library_id=l.id AND x.account_id=$1
         JOIN entities r ON r.id=b.parent_id
         CROSS JOIN LATERAL (
             SELECT count(*) AS songs,coalesce(sum(t.duration_ms),0)::bigint AS duration_ms
             FROM entities t WHERE t.parent_id=b.id AND t.kind='track' AND t.available) s
         WHERE ($2::uuid IS NULL OR p.collection_id=$2)",
        crate::rights::age_open!("b", "$1"),
        " ORDER BY p.collection_id,p.place,s.songs DESC,b.id"
    ))
    .bind(user)
    .bind(collection)
    .fetch_all(conn)
    .await
}

/// The volumes of a collection that this account has, in the order of its page.
/// None when there is no such collection for the account.
pub(crate) async fn volumes(
    conn: &mut PgConnection,
    user: Uuid,
    id: Uuid,
) -> Result<Option<Vec<Volume>>, ApiError> {
    let rows = albums(conn, user, Some(id)).await?;
    let volumes: Vec<Volume> = rows
        .chunk_by(|a, b| a.place == b.place)
        .map(|editions| Volume {
            year: year(editions),
            special: editions[0].special,
            albums: editions.iter().map(|row| row.album_id).collect(),
        })
        .collect();
    Ok((!volumes.is_empty()).then_some(volumes))
}

/// The year of a volume is that of its first edition.
fn year(editions: &[Row]) -> Option<i32> {
    editions.iter().filter_map(|row| row.year).min()
}

fn summary(id: Uuid, title: String, artist: Option<String>, rows: &[Row]) -> Summary {
    let volumes: Vec<&[Row]> = rows.chunk_by(|a, b| a.place == b.place).collect();
    let mut main: Vec<&[Row]> = volumes.iter().copied().filter(|v| !v[0].special).collect();
    if main.is_empty() {
        main = volumes.clone();
    }
    let years = || main.iter().filter_map(|editions| year(editions));
    let mut covers: Vec<Uuid> = main
        .iter()
        .filter_map(|editions| editions.iter().find(|row| row.cover))
        .map(|row| row.album_id)
        .collect();
    if covers.is_empty() {
        covers = main.iter().map(|editions| editions[0].album_id).collect();
    }
    if covers.len() > COVERS {
        let last = covers.len() - 1;
        covers = (0..COVERS)
            .map(|n| covers[n * last / (COVERS - 1)])
            .collect();
    }
    Summary {
        id,
        title,
        artist,
        owned: main.len(),
        total: None,
        first_year: years().min(),
        last_year: years().max(),
        covers,
        songs: volumes.iter().map(|editions| editions[0].songs).sum(),
        duration_ms: volumes.iter().map(|editions| editions[0].duration_ms).sum(),
    }
}

async fn collections(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Collections>, ApiError> {
    let mut conn = pool.acquire().await?;
    let rows = albums(&mut conn, session.user, None).await?;
    let names: Vec<(Uuid, String, Option<String>, Option<i64>)> = sqlx::query_as(concat!(
        "SELECT c.id,c.title,c.artist,CASE WHEN c.musicbrainz_id IS NOT NULL THEN (
                SELECT count(*) FROM collection_slots p
                WHERE p.category='series' AND p.collection_id=c.id AND NOT p.special AND NOT ",
        closed!(),
        ") END FROM collection_orders c WHERE c.category='series' AND c.id=ANY($2)"
    ))
    .bind(session.user)
    .bind(
        rows.chunk_by(|a, b| a.collection_id == b.collection_id)
            .map(|rows| rows[0].collection_id)
            .collect::<Vec<_>>(),
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut names: HashMap<Uuid, _> = names
        .into_iter()
        .map(|(id, title, artist, total)| (id, (title, artist, total)))
        .collect();
    let mut collections: Vec<Summary> = rows
        .chunk_by(|a, b| a.collection_id == b.collection_id)
        .filter_map(|rows| {
            let id = rows[0].collection_id;
            let (title, artist, total) = names.remove(&id)?;
            let mut summary = summary(id, title, artist, rows);
            summary.total = known(total);
            Some(summary)
        })
        .collect();
    collections.sort_by_cached_key(|c| {
        (
            std::cmp::Reverse(c.owned),
            // Whole albums before the singles of one record.
            std::cmp::Reverse(c.songs),
            c.title.to_lowercase(),
            c.artist.clone(),
            c.id,
        )
    });
    Ok(Json(Collections { collections }))
}

/// A series of special editions alone has no number of volumes.
fn known(total: Option<i64>) -> Option<usize> {
    total.filter(|total| *total > 0).map(|total| total as usize)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "MusicCollectionPath")]
struct Which {
    id: Uuid,
}

/// A volume that no library has, as the source names it.
type Missing = (
    i32,
    bool,
    Option<i32>,
    Option<String>,
    Option<String>,
    Option<i32>,
);

async fn collection(
    session: Session,
    State(pool): State<PgPool>,
    Path(Which { id }): Path<Which>,
) -> Result<Json<Collection>, ApiError> {
    let mut conn = pool.acquire().await?;
    let rows = albums(&mut conn, session.user, Some(id)).await?;
    if rows.is_empty() {
        return Err(hidden());
    }
    let (title, artist, sourced): (String, Option<String>, bool) = sqlx::query_as(
        "SELECT title,artist,musicbrainz_id IS NOT NULL FROM collection_orders WHERE category='series' AND id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(hidden)?;
    let missing: Vec<Missing> = if sourced {
        sqlx::query_as(concat!(
            "SELECT p.place,p.special,p.volume_number AS position,p.label,p.title,p.year
             FROM collection_slots p WHERE p.category='series' AND p.collection_id=$2 AND NOT ",
            closed!(),
            " AND p.place<>ALL($3) ORDER BY p.place"
        ))
        .bind(session.user)
        .bind(id)
        .bind(rows.iter().map(|row| row.place).collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    drop(conn);
    let mut summary = summary(id, title, artist, &rows);
    let shown = rows.chunk_by(|a, b| a.place == b.place);
    let titles = shown.clone().map(|e| (e[0].album_id, e[0].title.clone()));
    let mut names: HashMap<Uuid, String> =
        crate::metadata::other_names::known_as(&pool, titles.collect())
            .await?
            .into_iter()
            .collect();
    let mut entries: Vec<(i32, bool, Entry)> = shown
        .map(|editions| {
            let first = &editions[0];
            let entry = Entry {
                position: first.position,
                label: first.label.clone(),
                title: first.title.clone(),
                year: year(editions),
                album_id: Some(first.album_id),
                artist_id: Some(first.artist_id),
                artist: Some(first.artist.clone()),
                songs: Some(first.songs),
                known_as: names.remove(&first.album_id),
                editions: editions[1..].iter().map(|row| row.album_id).collect(),
            };
            (first.place, first.special, entry)
        })
        .collect();
    entries.extend(
        missing
            .into_iter()
            .map(|(place, special, position, label, title, year)| {
                let title = title
                    .or_else(|| label.clone())
                    .unwrap_or_else(|| summary.title.clone());
                let entry = Entry {
                    position,
                    label,
                    title,
                    year,
                    album_id: None,
                    artist_id: None,
                    artist: None,
                    songs: None,
                    known_as: None,
                    editions: Vec::new(),
                };
                (place, special, entry)
            }),
    );
    entries.sort_by_key(|(place, ..)| *place);
    let (special, main): (Vec<_>, Vec<_>) = entries.into_iter().partition(|entry| entry.1);
    if sourced {
        summary.total = known(Some(main.len() as i64));
    }
    let shelves = [(Kind::Main, main), (Kind::Special, special)]
        .into_iter()
        .filter(|(_, entries)| !entries.is_empty())
        .map(|(kind, entries)| Shelf {
            kind,
            title: None,
            entries: entries.into_iter().map(|(.., entry)| entry).collect(),
        })
        .collect();
    Ok(Json(Collection { summary, shelves }))
}
