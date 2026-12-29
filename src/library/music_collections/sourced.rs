//! The series that a source names with all volumes, and the albums of the
//! library in their places. The names of the albums add what the source lacks.
use std::collections::{HashMap, HashSet};

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Place, kept_places, names, tell, write};

/// Different volumes in the library that make a series worth showing.
const VOLUMES: usize = 3;

/// An album of a series as the source has it, with the albums of the library
/// that carry its record.
pub struct Volume {
    pub record: Uuid,
    pub title: String,
    pub year: Option<i32>,
    pub number: Option<String>,
    pub albums: Vec<Uuid>,
}

pub struct Sourced {
    /// The series at MusicBrainz.
    pub id: Uuid,
    pub title: String,
    pub volumes: Vec<Volume>,
}

/// One place for each number and for each special edition, in the order of the
/// source, the special ones last.
fn places(volumes: Vec<Volume>) -> Vec<Place> {
    let word = names::most_common(
        volumes
            .iter()
            .filter(|volume| volume.number.is_some())
            .filter_map(|volume| names::numbering(&volume.title)?.0),
    );
    let mut main: Vec<(String, Place)> = Vec::new();
    let mut special: Vec<(String, Place)> = Vec::new();
    for volume in volumes {
        let number = volume.number.as_deref().map(str::trim).unwrap_or_default();
        let (list, key) = if number.is_empty() {
            (&mut special, names::fold(&volume.title))
        } else {
            (&mut main, number.trim_start_matches('0').to_owned())
        };
        if let Some((_, place)) = list.iter_mut().find(|(other, _)| *other == key) {
            place.albums.extend(volume.albums);
            place.year = place.year.into_iter().chain(volume.year).min();
            continue;
        }
        let label = (!number.is_empty()).then(|| match word {
            Some(word) => format!("{word} {number}"),
            None => number.to_owned(),
        });
        let place = Place {
            special: number.is_empty(),
            position: number.parse().ok(),
            label,
            title: Some(volume.title),
            year: volume.year,
            record: Some(volume.record),
            albums: volume.albums,
        };
        list.push((key, place));
    }
    main.extend(special);
    main.into_iter().map(|(_, place)| place).collect()
}

/// The places of a series that a source gave, as they are kept.
pub(super) async fn frame(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Vec<Place>> {
    let mut places = kept_places(conn, id).await?;
    places.retain(|place| place.record.is_some());
    Ok(places)
}

/// Put the volumes that were found by name into the places of the source. The
/// number in a title counts more than the record that an album was matched to.
///
/// An album without a number belongs to the special edition of its title.
pub(super) fn merge(
    mut places: Vec<Place>,
    named: &[Place],
    titles: &HashMap<Uuid, String>,
) -> Vec<Place> {
    let by_number: HashSet<Uuid> = named
        .iter()
        .filter(|place| !place.special)
        .flat_map(|place| place.albums.iter().copied())
        .collect();
    let mut placed = HashSet::new();
    for place in &mut places {
        place
            .albums
            .retain(|album| !by_number.contains(album) && placed.insert(*album));
    }
    for volume in named {
        let mut volume = volume.clone();
        volume.albums.retain(|album| placed.insert(*album));
        if volume.albums.is_empty() {
            continue;
        }
        let folded = volume
            .albums
            .iter()
            .find_map(|album| titles.get(album))
            .map(|title| names::fold(title));
        let same = places.iter_mut().find(|place| {
            if volume.special {
                let title = place.title.as_deref().map(names::fold);
                return place.special && title.is_some() && title == folded;
            }
            !place.special && place.position == volume.position
        });
        match same {
            Some(place) => place.albums.append(&mut volume.albums),
            None => {
                let before = |place: &Place| {
                    !place.special && (volume.special || place.position < volume.position)
                };
                let at = if volume.special {
                    places.len()
                } else {
                    places.iter().rposition(before).map_or(0, |at| at + 1)
                };
                places.insert(at, volume);
            }
        }
    }
    for place in &mut places {
        place.albums.sort_unstable();
    }
    places
}

/// The titles of the albums in these places.
pub(super) async fn titles(
    conn: &mut PgConnection,
    places: &[Place],
) -> sqlx::Result<HashMap<Uuid, String>> {
    let albums: Vec<Uuid> = places
        .iter()
        .flat_map(|place| place.albums.iter().copied())
        .collect();
    let titles = sqlx::query_as("SELECT id,display_title FROM entities WHERE id=ANY($1)")
        .bind(albums)
        .fetch_all(conn)
        .await?;
    Ok(titles.into_iter().collect())
}

/// Keep a series of a source, when the library has enough of it. One that the
/// names have found already keeps its ID. Gives whether a page changed.
pub async fn save(pool: &PgPool, series: Sourced) -> sqlx::Result<bool> {
    let places = places(series.volumes);
    let owned: Vec<Uuid> = places
        .iter()
        .flat_map(|p| p.albums.iter().copied())
        .collect();
    if owned.is_empty() {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('music_collections'))")
        .execute(&mut *tx)
        .await?;
    let known: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM collection_orders WHERE category='series' AND musicbrainz_id=$1",
    )
    .bind(series.id)
    .fetch_optional(&mut *tx)
    .await?;
    let id = match known {
        Some(id) => id,
        None => {
            // The one that shares most albums, and at least half of its own.
            let named: Option<Uuid> = sqlx::query_scalar(
                "SELECT c.id FROM collection_orders c
                 JOIN music_collection_albums a ON a.collection_id=c.id
                 JOIN collection_slots p ON p.category='series' AND p.collection_id=c.id AND p.place=a.place AND NOT p.special
                 WHERE c.category='series' AND c.musicbrainz_id IS NULL AND c.id IN (
                     SELECT collection_id FROM music_collection_albums WHERE album_id=ANY($1))
                 GROUP BY c.id HAVING count(*) FILTER (WHERE a.album_id=ANY($1))*2>=count(*)
                 ORDER BY count(*) FILTER (WHERE a.album_id=ANY($1)) DESC,c.id LIMIT 1",
            )
            .bind(&owned)
            .fetch_optional(&mut *tx)
            .await?;
            let volumes = places.iter().filter(|p| !p.special && !p.albums.is_empty());
            if let Some(id) = named {
                id
            } else if volumes.count() >= VOLUMES {
                sqlx::query_scalar("INSERT INTO collection_orders(category,title) VALUES ('series',$1) RETURNING id")
                    .bind(&series.title)
                    .fetch_one(&mut *tx)
                    .await?
            } else {
                return Ok(false);
            }
        }
    };
    // What only the names tell of. In a place that the source gave earlier, an
    // album stays for the number in its title, not for a record it once had.
    let mut named: Vec<Place> = kept_places(&mut tx, id).await?;
    let titles = titles(&mut tx, &named).await?;
    for place in named.iter_mut().filter(|place| place.record.is_some()) {
        let position = place.position;
        place.albums.retain(|album| {
            let title = titles.get(album).and_then(|title| names::numbering(title));
            position.is_some() && title.map(|(_, number)| number) == position
        });
    }
    let places = merge(places, &named, &titles);
    let changed = write(&mut tx, id, &places).await?;
    // One artist for all of them is the artist of the series. A name for
    // several artists is none.
    let headed = sqlx::query(
        "UPDATE collection_orders c SET title=$2,musicbrainz_id=$3,
                artist=CASE WHEN c.artist_key IS NULL THEN n.artist ELSE c.artist END
         FROM (SELECT CASE WHEN count(DISTINCT r.display_title)=1 AND NOT bool_or(lower(r.display_title)=ANY($4))
                    THEN min(r.display_title) END AS artist
               FROM music_collection_albums a JOIN entities b ON b.id=a.album_id
               JOIN entities r ON r.id=b.parent_id WHERE a.collection_id=$1) n
         WHERE c.category='series' AND c.id=$1 AND (c.title,c.musicbrainz_id,c.artist) IS DISTINCT FROM
             ($2,$3,CASE WHEN c.artist_key IS NULL THEN n.artist ELSE c.artist END)",
    )
    .bind(id)
    .bind(&series.title)
    .bind(series.id)
    .bind(["various artists", "various", "va"].as_slice())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if changed || headed {
        tell(&mut tx, super::ADDRESS).await?;
    }
    tx.commit().await?;
    Ok(changed || headed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn volume(title: &str, number: Option<&str>, albums: &[u128]) -> Volume {
        Volume {
            record: Uuid::new_v4(),
            title: title.into(),
            year: None,
            number: number.map(Into::into),
            albums: albums.iter().copied().map(album).collect(),
        }
    }

    fn named(position: i32, albums: &[u128]) -> Place {
        Place {
            position: Some(position),
            label: Some(format!("Vol. {position}")),
            albums: albums.iter().copied().map(album).collect(),
            ..Place::default()
        }
    }

    fn shown(places: &[Place]) -> Vec<(Option<&str>, Vec<u128>)> {
        places
            .iter()
            .map(|p| {
                let albums = p.albums.iter().map(Uuid::as_u128).collect();
                (p.label.as_deref(), albums)
            })
            .collect()
    }

    #[test]
    fn a_missing_volume_has_its_place_and_specials_come_last() {
        let source = places(vec![
            volume("Best of Night Trains", None, &[9]),
            volume("Night Trains, Vol. 1", Some("1"), &[1]),
            volume("Night Trains, Vol. 2", Some("2"), &[]),
            volume("Night Trains, Vol. 2 (Japan)", Some("02"), &[]),
            volume("Night Trains, Vol. 4", Some("4"), &[]),
            volume("best of night trains", None, &[]),
        ]);
        assert_eq!(
            shown(&source),
            [
                (Some("Vol. 1"), vec![1]),
                (Some("Vol. 2"), vec![]),
                (Some("Vol. 4"), vec![]),
                (None, vec![9])
            ]
        );
        // Album 1 says that it is the second. The third is new to the source.
        let best = Place {
            special: true,
            albums: vec![album(8)],
            ..Place::default()
        };
        let titles = HashMap::from([(album(8), "Best Of: Night Trains".to_owned())]);
        let named = [named(2, &[1, 2]), named(3, &[3]), named(5, &[5]), best];
        let all = merge(source, &named, &titles);
        assert_eq!(
            shown(&all),
            [
                (Some("Vol. 1"), vec![]),
                (Some("Vol. 2"), vec![1, 2]),
                (Some("Vol. 3"), vec![3]),
                (Some("Vol. 4"), vec![]),
                (Some("Vol. 5"), vec![5]),
                (None, vec![8, 9])
            ]
        );
    }
}
