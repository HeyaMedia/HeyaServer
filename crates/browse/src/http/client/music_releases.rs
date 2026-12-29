//! New and coming releases of the artists that an account plays or loves.
use super::*;
use chrono::{Days, NaiveDate, Utc};
use std::collections::HashMap;

/// How long a release counts as new.
const RECENT: Days = Days::new(90);
const LIMIT: usize = 200;
/// Plays that make an artist one of the account's own.
const PLAYS: i64 = 5;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleasesQuery {
    /// Give singles too. Only albums and EPs without it.
    #[serde(default)]
    singles: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MusicReleases {
    /// Releases of the last 90 days, newest first.
    recent: Vec<MusicRelease>,
    /// Releases to come, the next one first.
    coming: Vec<MusicRelease>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct MusicRelease {
    id: Uuid,
    artist_id: Uuid,
    artist: String,
    /// The name of the artist in the language of the library, or else in Latin
    /// letters, when it is in another script.
    artist_known_as: Option<String>,
    title: String,
    /// Album, EP or Single.
    #[serde(rename = "type")]
    kind: String,
    date: NaiveDate,
    cover: Option<String>,
    /// The local album. Null when the account does not have it.
    album_id: Option<Uuid>,
}

/// The artists that the account has played often enough or loves. One that it
/// dislikes is none of them, and neither is the name for several artists.
const OWN: &str = concat!(
    "WITH marked AS MATERIALIZED (
         SELECT l.type,CASE e.kind WHEN 'artist' THEN e.id WHEN 'album' THEN e.parent_id
                       ELSE b.parent_id END AS id
         FROM lists l JOIN list_items i ON l.origin='saved' AND i.origin='saved' AND i.list_id=l.id JOIN entities e ON e.id=i.entity_id
         LEFT JOIN entities b ON e.kind='track' AND b.id=e.parent_id
         WHERE l.account_id=$1 AND e.kind IN ('artist','album','track')
           AND (l.type IN ('loved','liked') OR l.type='disliked' AND e.kind='artist')
     ), own AS MATERIALIZED (
         SELECT b.parent_id AS id FROM account_album_plays p JOIN entities b ON b.id=p.album_id
         WHERE p.account_id=$1 GROUP BY 1 HAVING sum(p.plays)>=$2
         UNION SELECT id FROM marked WHERE type<>'disliked'
         EXCEPT SELECT id FROM marked WHERE type='disliked'
     )
     SELECT r.release_id AS id,r.artist_id,e.display_title AS artist,r.title,r.kind,
            r.released_on AS date,r.cover
     FROM own JOIN artist_releases r ON r.artist_id=own.id
     JOIN entities e ON e.id=own.id AND e.available
     JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
     JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
     WHERE r.released_on>=$3 AND ($4 OR r.kind<>'Single')
       AND lower(e.display_title) NOT IN ('various artists','various','va')",
    crate::rights::age_open!("e", "$1"),
    " ORDER BY r.released_on DESC,e.sort_title,r.title,r.release_id,e.id"
);

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    artist_id: Uuid,
    artist: String,
    title: String,
    kind: String,
    date: NaiveDate,
    cover: Option<String>,
}

pub async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<ReleasesQuery>,
) -> Result<Json<MusicReleases>, ApiError> {
    let today = Utc::now().date_naive();
    let rows: Vec<Row> = sqlx::query_as(OWN)
        .bind(session.user)
        .bind(PLAYS)
        .bind(today - RECENT)
        .bind(query.singles)
        .fetch_all(&pool)
        .await?;
    // The same release can be listed once for each store, and an artist can be
    // in two libraries.
    let mut releases: Vec<Row> = Vec::new();
    let mut seen: HashMap<(String, String, String), usize> = HashMap::new();
    for row in rows {
        let name = (
            music_artist::key(&row.artist),
            music_artist::release_key(&row.title),
            row.kind.clone(),
        );
        match seen.get(&name) {
            Some(&at) => {
                let kept: &mut Row = &mut releases[at];
                // The one with a cover, and the first day.
                let date = kept.date.min(row.date);
                if kept.cover.is_none() && row.cover.is_some() {
                    *kept = row;
                }
                kept.date = date;
            }
            None => {
                seen.insert(name, releases.len());
                releases.push(row);
            }
        }
    }
    let (mut coming, mut recent): (Vec<Row>, Vec<Row>) =
        releases.into_iter().partition(|row| row.date > today);
    coming.reverse();
    coming.truncate(LIMIT);
    recent.sort_by_key(|row| std::cmp::Reverse(row.date));
    recent.truncate(LIMIT);

    let artists: Vec<Uuid> = coming.iter().chain(&recent).map(|r| r.artist_id).collect();
    let albums = music_artist::albums(&pool, session.user, &artists).await?;
    let mut of: HashMap<Uuid, Vec<music_artist::OwnedAlbum>> = HashMap::new();
    for album in albums {
        of.entry(album.artist).or_default().push(album);
    }
    let titles = coming.iter().chain(&recent);
    let titles = titles.map(|r| (r.artist_id, r.artist.clone())).collect();
    let names: HashMap<Uuid, String> = crate::metadata::other_names::known_as(&pool, titles)
        .await?
        .into_iter()
        .collect();
    let shown = |row: Row| {
        let album_id = of.get(&row.artist_id).and_then(|albums| {
            music_artist::owned_release(albums, Some(row.id), &row.title, &row.kind)
        });
        MusicRelease {
            id: row.id,
            artist_id: row.artist_id,
            cover: row
                .cover
                .and_then(|source| artwork::release_cover(row.artist_id, &source)),
            artist: row.artist,
            artist_known_as: names.get(&row.artist_id).cloned(),
            title: row.title,
            kind: row.kind,
            date: row.date,
            album_id,
        }
    };
    Ok(Json(MusicReleases {
        recent: recent.into_iter().map(shown).collect(),
        coming: coming.into_iter().map(shown).collect(),
    }))
}
