//! The music of a series of albums, such as Dream Dance: a radio over all of
//! it, a trip through time with one song of each volume, and the volumes one
//! after another. None of them needs the music analysis.

use std::collections::{HashMap, HashSet};

use super::*;
use crate::http::music_collections::{self, Volume};

/// Songs drawn of a volume, at least. Copies and files that cannot play fall
/// out, and what the listener likes needs a choice to win.
const DRAWN: usize = 6;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
// The films have a CollectionOrder of their own.
#[schemars(rename = "MusicCollectionOrder")]
pub(super) enum CollectionOrder {
    /// Random songs of the whole series.
    #[default]
    Radio,
    /// One song of each volume, in the order of the series.
    Trip,
    /// Whole volumes one after another, from the first.
    Series,
}

/// The longest queue of a collection: a queue holds no more.
const LONGEST: usize = 500;

/// How many songs a request gets. A trip and a series run to their end.
pub(super) fn length(order: CollectionOrder, limit: Option<usize>) -> Result<usize, ApiError> {
    let limit = limit.unwrap_or(match order {
        CollectionOrder::Radio => 50,
        CollectionOrder::Trip | CollectionOrder::Series => LONGEST,
    });
    (1..=LONGEST)
        .contains(&limit)
        .then_some(limit)
        .ok_or_else(invalid)
}

/// The volumes that a request means, in the order of the series.
fn chosen(
    mut volumes: Vec<Volume>,
    order: CollectionOrder,
    from: Option<i32>,
    to: Option<i32>,
) -> Vec<Volume> {
    if from.is_some() || to.is_some() {
        volumes.retain(|volume| {
            volume.year.is_some_and(|year| {
                from.is_none_or(|from| year >= from) && to.is_none_or(|to| year <= to)
            })
        });
    }
    // "Best of" stands beside the series, and most of its songs are in it.
    if order != CollectionOrder::Radio && volumes.iter().any(|volume| !volume.special) {
        volumes.retain(|volume| !volume.special);
    }
    volumes
}

/// `wanted` places among `count`, evenly spread, with the first and the last.
fn spread(count: usize, wanted: usize) -> Vec<usize> {
    if count <= wanted || wanted < 2 {
        return (0..count.min(wanted)).collect();
    }
    (0..wanted)
        .map(|place| (place * (count - 1) + (wanted - 1) / 2) / (wanted - 1))
        .collect()
}

pub(super) async fn queue(
    conn: &mut PgConnection,
    user: Uuid,
    id: Uuid,
    order: CollectionOrder,
    (from, to): (Option<i32>, Option<i32>),
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(invalid());
    }
    let volumes = music_collections::volumes(conn, user, id)
        .await?
        .ok_or_else(hidden)?;
    let volumes = chosen(volumes, order, from, to);
    if volumes.is_empty() {
        return Ok(Vec::new());
    }
    if order == CollectionOrder::Series {
        return series(conn, &volumes, limit).await;
    }
    let chance = draw::chance();
    let each = match order {
        CollectionOrder::Radio => DRAWN.max(limit * 3 / volumes.len()),
        CollectionOrder::Trip | CollectionOrder::Series => DRAWN,
    };
    let (places, albums): (Vec<i32>, Vec<Uuid>) = volumes
        .iter()
        .enumerate()
        .flat_map(|(place, volume)| {
            volume
                .albums
                .iter()
                .map(move |album| (place as i32, *album))
        })
        .unzip();
    // Skits and the whole CD as one file break a queue. They play only for a
    // volume that has nothing else. An unknown length passes.
    let drawn: Vec<(i32, Uuid)> = sqlx::query_as(
        "SELECT place, id FROM (
             SELECT v.place, t.id, s.fits,
                    bool_or(s.fits) OVER (PARTITION BY v.place) AS better,
                    row_number() OVER (PARTITION BY v.place
                        ORDER BY s.fits DESC, uuid_hash_extended(t.id, $3)) AS turn
             FROM unnest($1::integer[], $2::uuid[]) v(place, album)
             JOIN entities t ON t.parent_id = v.album AND t.kind = 'track' AND t.available
             CROSS JOIN LATERAL (
                 SELECT coalesce(t.duration_ms, 180000) BETWEEN 60000 AND 1200000 AS fits
             ) s
         ) d WHERE turn <= $4 AND (fits OR NOT better)",
    )
    .bind(places)
    .bind(albums)
    .bind(chance as i64)
    .bind(each as i64)
    .fetch_all(&mut *conn)
    .await?;
    let place: HashMap<Uuid, i32> = drawn.iter().map(|(place, id)| (*id, *place)).collect();
    let ids: Vec<_> = place.keys().copied().collect();
    let songs = mixes::tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|mut track| {
            let place = place[&track.id];
            // The songs of two editions count for one volume.
            track.album = volumes[place as usize].albums[0];
            let score = draw::part(chance, track.id) + track.feedback() * 0.25;
            (place, track, score)
        });
    if order == CollectionOrder::Trip {
        return Ok(trip(songs.collect(), limit));
    }
    let ranked = songs.map(|(_, track, score)| (track, score)).collect();
    let blocked = mixes::blocked_recordings(conn, user, &[], false).await?;
    Ok(mixes::select(ranked, limit, blocked, None))
}

/// Whole volumes in their own order, each in the edition that the page shows.
/// As when an album is played by hand, a thumbs down leaves no song out.
async fn series(
    conn: &mut PgConnection,
    volumes: &[Volume],
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let albums: Vec<Uuid> = volumes.iter().map(|volume| volume.albums[0]).collect();
    Ok(sqlx::query_scalar(
        "SELECT t.id FROM unnest($1::uuid[]) WITH ORDINALITY v(album, place)
         JOIN entities t ON t.parent_id = v.album AND t.kind = 'track' AND t.available
         LEFT JOIN entity_specs m ON m.kind='track' AND m.id = t.id
         WHERE EXISTS (
             SELECT FROM entity_files s JOIN library_files f ON f.id = s.file_id
             WHERE s.entity_id = t.id AND f.class = 'primary' AND f.status = 'ok'
         )
         ORDER BY v.place, m.disc_number, m.track_number, t.sort_title, t.id LIMIT $2",
    )
    .bind(albums)
    .bind(limit as i64)
    .fetch_all(conn)
    .await?)
}

/// The best song of each volume that no other volume has given.
fn trip(songs: Vec<(i32, mixes::Track, f32)>, limit: usize) -> Vec<Uuid> {
    let mut volumes = std::collections::BTreeMap::<i32, Vec<(mixes::Track, f32)>>::new();
    for (place, track, score) in songs {
        volumes.entry(place).or_default().push((track, score));
    }
    let mut volumes: Vec<_> = volumes.into_values().collect();
    let stops: HashSet<usize> = spread(volumes.len(), limit).into_iter().collect();
    let mut stop = 0..;
    volumes.retain(|_| stops.contains(&stop.next().unwrap_or(usize::MAX)));
    let mut given = mixes::Recordings::default();
    let mut previous = None;
    let mut queue = Vec::new();
    for mut songs in volumes {
        songs.sort_by(|(a, score_a), (b, score_b)| {
            (Some(b.artist) != previous)
                .cmp(&(Some(a.artist) != previous))
                .then(score_b.total_cmp(score_a))
                .then(a.id.cmp(&b.id))
        });
        if let Some((track, _)) = songs.iter().find(|(track, _)| given.reserve(track)) {
            previous = Some(track.artist);
            queue.push(track.id);
        }
    }
    queue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_trip_keeps_both_ends_and_even_steps() {
        assert_eq!(spread(3, 5), [0, 1, 2]);
        assert_eq!(spread(95, 3), [0, 47, 94]);
        assert_eq!(spread(5, 1), [0]);
        assert_eq!(spread(0, 5), [0; 0]);
        for wanted in 2..95 {
            let places = spread(95, wanted);
            assert_eq!((places[0], places[wanted - 1]), (0, 94));
            assert!(places.is_sorted_by(|a, b| a < b), "{wanted}: {places:?}");
        }
    }

    #[test]
    fn years_and_specials_choose_the_volumes() {
        let volume = |year, special| Volume {
            year,
            special,
            albums: vec![Uuid::nil()],
        };
        let count = |order, from, to| {
            let all = vec![
                volume(Some(1997), false),
                volume(None, false),
                volume(Some(2005), false),
                volume(Some(2005), true),
            ];
            chosen(all, order, from, to).len()
        };
        assert_eq!(count(CollectionOrder::Radio, None, None), 4);
        assert_eq!(count(CollectionOrder::Trip, None, None), 3);
        assert_eq!(count(CollectionOrder::Series, None, None), 3);
        assert_eq!(count(CollectionOrder::Radio, Some(1997), Some(2005)), 3);
        assert_eq!(count(CollectionOrder::Radio, None, Some(1997)), 1);
        assert_eq!(count(CollectionOrder::Trip, Some(2005), None), 1);
        assert_eq!(count(CollectionOrder::Radio, Some(2010), None), 0);
        let specials = vec![volume(Some(2000), true)];
        assert_eq!(chosen(specials, CollectionOrder::Trip, None, None).len(), 1);
    }
}
