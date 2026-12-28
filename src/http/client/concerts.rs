//! The concerts of an artist, and what music papers write. Heya asks for them only when somebody opens the
//! artist, and keeps them in memory for a while: their sources allow no more.
use std::{collections::HashMap, sync::LazyLock};

use axum::{
    Json,
    extract::{Path, State},
};
use heya_metadata_client::api::{ArtistConcerts, ArtistNews, Concert};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Identity, Session,
    music_lookup::{Lazy, known},
};
use crate::{
    http::{ApiError, sonic::song_key},
    rights::Age,
};

static CONCERTS: LazyLock<Lazy<ArtistConcerts>> = LazyLock::new(Lazy::new);
static NEWS: LazyLock<Lazy<ArtistNews>> = LazyLock::new(Lazy::new);

#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "MusicNews")]
pub(super) struct News {
    /// `ready`, or `pending` when the same request should be sent again.
    state: &'static str,
    /// The newest first.
    stories: Vec<NewsTitle>,
}

/// Name the paper beside the title, and link to the story.
#[derive(Debug, Serialize, JsonSchema)]
struct NewsTitle {
    title: String,
    url: String,
    /// In RFC 3339.
    published_at: String,
    paper: String,
    paper_url: String,
}

pub(super) async fn news(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<News>, ApiError> {
    let (artist, lookups) = known(&pool, session.user, id).await?;
    let found = match artist {
        Some(artist) => {
            let ask = move |client: heya_metadata_client::Client| async move {
                client.news(artist).await
            };
            NEWS.get(artist, lookups, ask).await?
        }
        None => Some(Default::default()),
    };
    Ok(Json(News {
        state: if found.is_some() { "ready" } else { "pending" },
        stories: found
            .iter()
            .flat_map(|found| &found.stories)
            .map(|story| NewsTitle {
                title: story.title.clone(),
                url: story.url.clone(),
                published_at: story.published_at.clone(),
                paper: story.paper.clone(),
                paper_url: story.paper_url.clone(),
            })
            .collect(),
    }))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Concerts {
    /// `ready`, or `pending` when the same request should be sent again. What
    /// is known already is there all the same.
    state: &'static str,
    /// Name each with its link beside its concerts.
    sources: Vec<ConcertSource>,
    /// From today on, the next one first.
    coming: Vec<LiveConcert>,
    /// Before today, the last one first.
    past: Vec<LiveConcert>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ConcertSource {
    id: String,
    name: String,
    /// The artist's page there.
    url: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct LiveConcert {
    /// The same in every answer. Only together with `source` it names one.
    id: String,
    /// The `id` of its source.
    source: String,
    /// The date at the place, as `2026-12-28`.
    day: String,
    /// The moment it starts, in RFC 3339.
    starts_at: Option<String>,
    /// The same on the clocks of the place, as `20:00`.
    local_time: Option<String>,
    /// `planned`, `moved`, `postponed`, `cancelled` or `over`.
    status: String,
    title: Option<String>,
    tour: Option<String>,
    venue: Option<String>,
    city: Option<String>,
    /// Two capital letters.
    country: Option<String>,
    /// Its page at the source. Always link to it.
    url: Option<String>,
    /// What was played, in order.
    songs: Vec<PlayedSong>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PlayedSong {
    title: String,
    /// The library's song by this artist with that title. Null when there is
    /// none. One that the account's age limit hides is not in the list at all. A list of these holds only the person's own songs.
    song: Option<Uuid>,
    /// Such as an encore.
    part: Option<String>,
    /// Of a cover.
    original_artist: Option<String>,
    note: Option<String>,
    /// Played from a tape, not by them.
    tape: bool,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Concerts>, ApiError> {
    let (artist, lookups) = known(&pool, session.user, id).await?;
    let found = match artist {
        Some(artist) => {
            let ask = move |client: heya_metadata_client::Client| async move {
                client.concerts(artist).await
            };
            let settled = |found: &ArtistConcerts| !found.reading;
            CONCERTS.get_when(artist, lookups, settled, ask).await?
        }
        None => Some(Default::default()),
    };
    let state = match &found {
        Some(found) if !found.reading => "ready",
        _ => "pending",
    };
    let found = found.unwrap_or_default();
    let songs = if found.past.iter().any(|concert| !concert.songs.is_empty()) {
        own_songs(&pool, id, session.rights.age).await?
    } else {
        OwnSongs::new()
    };
    let shown = |concerts: &[Concert]| concerts.iter().map(|one| live(one, &songs)).collect();
    Ok(Json(Concerts {
        state,
        sources: found
            .sources
            .iter()
            .map(|source| ConcertSource {
                id: source.provider.clone(),
                name: source.name.clone(),
                url: source.url.clone(),
            })
            .collect(),
        coming: shown(&found.coming),
        past: shown(&found.past),
    }))
}

/// The artist's songs by title, of each the one from the first album. None for
/// one that is there, but not for the age of this account.
type OwnSongs = HashMap<String, Option<Uuid>>;

async fn own_songs(pool: &PgPool, artist: Uuid, age: Age) -> sqlx::Result<OwnSongs> {
    let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT t.id,t.title,(true{}) FROM entities a JOIN entities t ON t.parent_id=a.id
             AND t.kind='track' AND t.available
         LEFT JOIN music_albums m ON m.entity_id=a.id
         WHERE a.parent_id=$1 AND a.kind='album' AND a.available
         ORDER BY m.release_type IS DISTINCT FROM 'album',a.release_date NULLS LAST,a.year,t.id",
        age.condition("t")
    )))
    .bind(artist)
    .fetch_all(pool)
    .await?;
    Ok(by_title(rows))
}

fn by_title(rows: Vec<(Uuid, String, bool)>) -> OwnSongs {
    let mut songs = OwnSongs::new();
    for (id, title, open) in rows {
        let song = songs.entry(song_key(&title)).or_default();
        *song = song.or(open.then_some(id));
    }
    songs
}

fn live(concert: &Concert, songs: &OwnSongs) -> LiveConcert {
    LiveConcert {
        id: concert.id.clone(),
        source: concert.provider.clone(),
        day: concert.day.clone(),
        starts_at: concert.starts_at.clone(),
        local_time: concert.local_time.clone(),
        status: concert.status.clone(),
        title: concert.title.clone(),
        tour: concert.tour.clone(),
        venue: concert.venue.clone(),
        city: concert.city.clone(),
        country: concert.country.clone(),
        url: concert.url.clone(),
        songs: concert
            .songs
            .iter()
            .filter_map(|song| {
                let own = match songs.get(&song_key(&song.title)) {
                    // Not even its title shows.
                    Some(None) => return None,
                    own => own.copied().flatten(),
                };
                Some(PlayedSong {
                    title: song.title.clone(),
                    song: own,
                    part: song.part.clone(),
                    original_artist: song.original_artist.clone(),
                    note: song.note.clone(),
                    tape: song.tape,
                })
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use heya_metadata_client::api::ConcertSong;

    use super::*;

    #[test]
    fn a_played_song_is_the_own_one_of_that_title() {
        let own = Uuid::from_u128(1);
        let songs = by_title(vec![
            (Uuid::from_u128(2), "Low Water (Radio Edit)".into(), false),
            (own, "Low Water (Album Version)".into(), true),
            (Uuid::from_u128(3), "Closed Harbour".into(), false),
        ]);
        let song = |title: &str| ConcertSong {
            title: title.into(),
            ..Default::default()
        };
        let concert = Concert {
            songs: ["Low Water", "Closed Harbour", "Night Ferry"]
                .map(song)
                .into(),
            ..Default::default()
        };
        let found: Vec<_> = live(&concert, &songs)
            .songs
            .into_iter()
            .map(|song| (song.title, song.song))
            .collect();
        // The library lacks the last one. Of the closed one nothing shows.
        assert_eq!(
            found,
            [
                ("Low Water".into(), Some(own)),
                ("Night Ferry".into(), None)
            ]
        );
    }
}
