//! An artist's published chart and releases, matched to the songs this account can play.
use super::*;
use std::collections::{HashMap, HashSet};

/// Songs returned by play count.
const PLAYED: usize = 20;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ArtistCatalog {
    /// The metadata service's popular songs, most popular first.
    top_tracks: Vec<ChartTrack>,
    /// This account's most played songs by the artist.
    played: Vec<PlayedTrack>,
    discography: Vec<ReleaseGroup>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ChartTrack {
    /// Position in the chart, from 1.
    rank: usize,
    title: String,
    /// Null when no playable song has this title.
    track_id: Option<Uuid>,
    album_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlayedTrack {
    track_id: Uuid,
    album_id: Uuid,
    plays: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReleaseGroup {
    /// Album, EP or Single.
    #[serde(rename = "type")]
    kind: String,
    /// Releases of this type that the metadata service lists.
    total: i64,
    /// Listed items that the account has.
    owned: usize,
    items: Vec<ReleaseItem>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReleaseItem {
    id: String,
    title: String,
    date: String,
    cover: Option<String>,
    /// The local album. Null when the account does not have it.
    album_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct OwnedTrack {
    id: Uuid,
    album_id: Uuid,
    title: String,
    plays: i64,
}

#[derive(sqlx::FromRow)]
pub(super) struct OwnedAlbum {
    id: Uuid,
    pub(super) artist: Uuid,
    title: String,
    release_type: Option<String>,
    provider: Option<Uuid>,
}

/// Drop guest and remaster notes. Live, remix and other versions stay distinct.
fn base(title: &str) -> &str {
    let mut title = title.trim();
    loop {
        let note = |text: &str| {
            let text = text.trim().to_lowercase();
            ["feat.", "feat ", "ft.", "featuring ", "with "]
                .iter()
                .any(|start| text.starts_with(start))
                || text.contains("remaster")
        };
        let open = match title.chars().last() {
            Some(')') => title.rfind('('),
            Some(']') => title.rfind('['),
            _ => None,
        };
        let next = open
            .filter(|&at| at > 0 && note(&title[at + 1..title.len() - 1]))
            .or_else(|| title.rfind(" - ").filter(|&at| note(&title[at + 3..])));
        match next {
            Some(at) => title = title[..at].trim_end(),
            None => return title,
        }
    }
}

pub(super) fn key(title: &str) -> String {
    let folded: String = title
        .replace('&', "and")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if folded.is_empty() {
        title.trim().to_lowercase()
    } else {
        folded
    }
}

pub(super) fn release_key(title: &str) -> String {
    let title = title.trim();
    let title = title
        .strip_suffix(" - Single")
        .or_else(|| title.strip_suffix(" - EP"))
        .unwrap_or(title);
    key(base(title))
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn chart(links: &Value, tracks: &[OwnedTrack]) -> Vec<ChartTrack> {
    let (mut exact, mut loose) = (HashMap::new(), HashMap::new());
    // Tracks arrive best first, so the first song with a title keeps it.
    for track in tracks {
        exact.entry(key(&track.title)).or_insert(track);
        loose.entry(key(base(&track.title))).or_insert(track);
    }
    let mut seen = HashSet::new();
    links
        .get("popular")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|title| seen.insert(key(base(title))))
        .enumerate()
        .map(|(index, title)| {
            let hit = exact
                .get(&key(title))
                .or_else(|| loose.get(&key(base(title))));
            ChartTrack {
                rank: index + 1,
                title: title.to_string(),
                track_id: hit.map(|t| t.id),
                album_id: hit.map(|t| t.album_id),
            }
        })
        .collect()
}

/// The album of an artist that is this release, by its record or else by title
/// and type.
pub(super) fn owned_release(
    albums: &[OwnedAlbum],
    record: Option<Uuid>,
    title: &str,
    kind: &str,
) -> Option<Uuid> {
    let name = release_key(title);
    albums
        .iter()
        .find(|a| record.is_some() && a.provider == record)
        .or_else(|| {
            // A title track single is not the album of the same name.
            albums.iter().find(|a| {
                a.release_type
                    .as_deref()
                    .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case(kind))
                    && release_key(&a.title) == name
            })
        })
        .map(|a| a.id)
}

fn discography(links: &Value, albums: &[OwnedAlbum]) -> Vec<ReleaseGroup> {
    let mut groups = Vec::new();
    for group in links
        .get("discography")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(kind) = text(group, "type") else {
            continue;
        };
        let mut items: Vec<ReleaseItem> = Vec::new();
        // The same release can be listed once for each store.
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for item in group
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(id), Some(title), Some(date)) =
                (text(item, "id"), text(item, "title"), text(item, "date"))
            else {
                continue;
            };
            let name = release_key(title);
            let album_id = owned_release(albums, Uuid::parse_str(id).ok(), title, kind);
            let release = ReleaseItem {
                id: id.to_string(),
                title: title.to_string(),
                date: date.to_string(),
                cover: text(item, "cover").map(str::to_string),
                album_id,
            };
            match seen.get(&(name.clone(), date.to_string())) {
                Some(&at) => {
                    let kept: &mut ReleaseItem = &mut items[at];
                    if kept.album_id.is_none() && release.album_id.is_some() {
                        *kept = release;
                    } else if kept.cover.is_none() {
                        kept.cover = release.cover;
                    }
                }
                None => {
                    seen.insert((name, date.to_string()), items.len());
                    items.push(release);
                }
            }
        }
        groups.push(ReleaseGroup {
            kind: kind.to_string(),
            total: group.get("total").and_then(Value::as_i64).unwrap_or(0),
            owned: items.iter().filter(|i| i.album_id.is_some()).count(),
            items,
        });
    }
    groups
}

/// The artist and accessible copies of the same identity, and the songs of
/// theirs that the account can play, the most played by it first.
async fn owned(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
) -> Result<(Vec<Uuid>, Vec<OwnedTrack>), ApiError> {
    // The requested artist first, then accessible copies with the same identity.
    let artists: Vec<Uuid> = sqlx::query_scalar(
        "WITH requested AS MATERIALIZED (
             SELECT e.id,m.provider_entity_key AS provider FROM entities e
             JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
             LEFT JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             WHERE e.id=$2 AND e.kind='artist' AND e.available
         )
         SELECT id FROM requested
         UNION ALL
         SELECT e.id FROM requested r
         JOIN entity_metadata m ON m.provider_entity_key=r.provider AND m.match_state='ready'
         JOIN entities e ON e.id=m.entity_id AND e.kind='artist' AND e.available AND e.id<>r.id
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1",
    )
    .bind(user)
    .bind(id)
    .fetch_all(pool)
    .await?;
    if artists.is_empty() {
        return Err(hidden());
    }
    // Their own songs, and songs that credit them on another artist's album.
    let tracks: Vec<OwnedTrack> = sqlx::query_as(
        "WITH owned AS MATERIALIZED (
             SELECT t.id FROM entities al
             JOIN entities t ON t.parent_id=al.id AND t.kind='track'
             WHERE al.parent_id=ANY($2) AND al.kind='album'
             UNION
             SELECT c.entity_id FROM music_contributors c
             WHERE c.artist_id=ANY($2) AND c.role IN ('performer','featured')
         )
         SELECT t.id,al.id AS album_id,t.display_title AS title,
                coalesce(p.play_count,0)::bigint AS plays
         FROM owned o
         JOIN entities t ON t.id=o.id AND t.kind='track' AND t.available
         JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
         JOIN entities al ON al.id=t.parent_id AND al.available
         LEFT JOIN music_albums ma ON ma.id=al.id
         LEFT JOIN entity_progress p ON p.entity_id=t.id AND p.account_id=$1
         ORDER BY plays DESC,(al.parent_id=ANY($2)) DESC,
                  (lower(ma.release_type)='album') DESC NULLS LAST,al.year NULLS LAST,al.id,t.id",
    )
    .bind(user)
    .bind(&artists)
    .fetch_all(pool)
    .await?;
    Ok((artists, tracks))
}

/// What the service says about the first of these artists that it knows.
async fn links(pool: &PgPool, artists: &[Uuid]) -> Result<Value, ApiError> {
    let mut links = Value::Null;
    for &artist in artists {
        (links, _) = crate::metadata::display_links(pool, artist).await?;
        if links.get("popular").is_some() || links.get("discography").is_some() {
            break;
        }
    }
    Ok(links)
}

/// The songs of the popular chart that the library has, the best first.
pub(super) async fn popular(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Vec<Uuid>, ApiError> {
    let (artists, tracks) = owned(pool, user, id).await?;
    let chart = chart(&links(pool, &artists).await?, &tracks);
    Ok(chart.into_iter().filter_map(|song| song.track_id).collect())
}

/// The albums of these artists that the account can see.
pub(super) async fn albums(
    pool: &PgPool,
    user: Uuid,
    artists: &[Uuid],
) -> sqlx::Result<Vec<OwnedAlbum>> {
    sqlx::query_as(
        "SELECT al.id,al.parent_id AS artist,al.display_title AS title,ma.release_type,
                m.provider_entity_key AS provider
         FROM entities al
         JOIN libraries l ON l.id=al.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=al.library_id AND g.account_id=$1
         LEFT JOIN music_albums ma ON ma.id=al.id
         LEFT JOIN entity_metadata m ON m.entity_id=al.id AND m.match_state='ready'
         WHERE al.parent_id=ANY($2) AND al.kind='album' AND al.available
         ORDER BY al.year NULLS LAST,al.id",
    )
    .bind(user)
    .bind(artists)
    .fetch_all(pool)
    .await
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ArtistCatalog>, ApiError> {
    let (artists, tracks) = owned(&pool, session.user, id).await?;
    let albums = albums(&pool, session.user, &artists).await?;
    let links = links(&pool, &artists).await?;
    let played = tracks
        .iter()
        .filter(|t| t.plays > 0)
        .take(PLAYED)
        .map(|t| PlayedTrack {
            track_id: t.id,
            album_id: t.album_id,
            plays: t.plays,
        })
        .collect();
    Ok(Json(ArtistCatalog {
        top_tracks: chart(&links, &tracks),
        played,
        discography: discography(&links, &albums),
    }))
}
