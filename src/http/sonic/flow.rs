//! The order inside a batch of songs that is already chosen: songs that a player
//! can mix follow each other. No song comes in or goes out for it.
use std::collections::{HashMap, HashSet};

use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    super::ApiError,
    mixes::{self, Track},
};

/// Songs that a small request chooses, to have an order to pick from.
pub(super) const BATCH: usize = 10;
/// A player stretches a song by up to 6 %. The measured tempo has steps of
/// about 3 BPM, so a little more counts as fitting.
const TEMPO: f32 = 1.07;

#[derive(Clone, Copy, Default)]
struct Beat {
    tempo: Option<f32>,
    /// The place on the circle of fifths. A minor key has that of its major.
    key: Option<u8>,
}

impl Beat {
    /// What parts two songs, less is better: first the tempo, then the key. A
    /// value that is not known counts as one that does not fit.
    fn apart(self, other: Self) -> (bool, bool) {
        let tempo = self.tempo.zip(other.tempo).is_some_and(|(a, b)| {
            // Half and double tempo have the same beats.
            let octaves = (a / b).log2();
            (octaves - octaves.round()).abs() <= TEMPO.log2()
        });
        let key = self.key.zip(other.key).is_some_and(|(a, b)| {
            let steps = a.abs_diff(b);
            steps.min(12 - steps) <= 1
        });
        (!tempo, !key)
    }
}

/// The place of a key such as `A# minor` on the circle of fifths.
fn fifths(name: &str) -> Option<u8> {
    let (root, mode) = name.split_once(' ')?;
    let pitch = match root {
        "C" => 0,
        "C#" => 1,
        "D" => 2,
        "D#" => 3,
        "E" => 4,
        "F" => 5,
        "F#" => 6,
        "G" => 7,
        "G#" => 8,
        "A" => 9,
        "A#" => 10,
        "B" => 11,
        _ => return None,
    };
    let major = match mode {
        "major" => pitch,
        "minor" => pitch + 3,
        _ => return None,
    };
    Some(major * 7 % 12)
}

/// Put the songs in an order that a player can mix, from `after` on, the song
/// that plays before them. Without it the first song stays the first.
pub(super) async fn ordered(
    conn: &mut PgConnection,
    user: Uuid,
    after: Option<Uuid>,
    ids: Vec<Uuid>,
) -> Result<Vec<Uuid>, ApiError> {
    if ids.len() + usize::from(after.is_some()) < 3 {
        return Ok(ids);
    }
    let wanted: Vec<_> = after.into_iter().chain(ids.iter().copied()).collect();
    let tracks: HashMap<Uuid, Track> = mixes::tracks(conn, user, &wanted)
        .await?
        .into_iter()
        .map(|track| (track.id, track))
        .collect();
    if ids.iter().any(|id| !tracks.contains_key(id)) {
        return Ok(ids);
    }
    let files: Vec<_> = tracks.values().map(|track| track.file_id).collect();
    let beats: HashMap<Uuid, Beat> = sqlx::query_as::<_, (Uuid, Option<f32>, Option<String>)>(
        "SELECT file_id,tempo_bpm,musical_key FROM sonic_analysis WHERE file_id=ANY($1)",
    )
    .bind(files)
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|(file, tempo, key)| {
        let key = key.as_deref().and_then(fifths);
        (file, Beat { tempo, key })
    })
    .collect();
    let beat = |id: &Uuid| {
        let track = tracks.get(id)?;
        Some(beats.get(&track.file_id).copied().unwrap_or_default())
    };
    // As when they were chosen: neither the same people twice in a row, nor a
    // cover beside the original.
    let apart = |a: &Uuid, b: &Uuid| match (tracks.get(a), tracks.get(b)) {
        (Some(a), Some(b)) => !a.song.same_title(&b.song) && !a.song.shares_people(&b.song),
        _ => true,
    };
    let artist = |id: &Uuid| tracks[id].artist;
    Ok(chain(after, ids, beat, apart, artist))
}

fn chain(
    after: Option<Uuid>,
    ids: Vec<Uuid>,
    beat: impl Fn(&Uuid) -> Option<Beat>,
    apart: impl Fn(&Uuid, &Uuid) -> bool,
    artist: impl Fn(&Uuid) -> Uuid,
) -> Vec<Uuid> {
    let beside = |ids: &[Uuid]| {
        let all: Vec<_> = after.iter().chain(ids).collect();
        all.windows(2).filter(|two| !apart(two[0], two[1])).count()
    };
    let mut left = ids.clone();
    let mut last = after;
    let mut order = Vec::with_capacity(ids.len());
    while !left.is_empty() {
        let mut counts = HashMap::<Uuid, usize>::new();
        for id in &left {
            *counts.entry(artist(id)).or_default() += 1;
        }
        // An artist with half of what is left goes whenever it can, or its
        // songs would end up side by side.
        let crowded: HashSet<_> = counts
            .into_iter()
            .filter(|(_, songs)| songs * 2 > left.len())
            .map(|(artist, _)| artist)
            .collect();
        let best = left
            .iter()
            .enumerate()
            .min_by_key(|(place, id)| {
                let Some(last) = last.as_ref() else {
                    return (false, false, (false, false), *place);
                };
                let steps = beat(last).unwrap_or_default();
                let steps = steps.apart(beat(id).unwrap_or_default());
                (
                    !apart(last, id),
                    !crowded.contains(&artist(id)),
                    steps,
                    *place,
                )
            })
            .map(|(place, _)| place)
            .unwrap_or_default();
        let id = left.remove(best);
        order.push(id);
        last = Some(id);
    }
    if beside(&order) > beside(&ids) {
        ids
    } else {
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> Uuid {
        Uuid::from_u128(n as u128 + 1)
    }

    /// Songs as tempo, key and artist, and the order that they get.
    fn order(after: Option<usize>, songs: &[(f32, &str, usize)]) -> Vec<usize> {
        let at = |id: &Uuid| songs[id.as_u128() as usize - 1];
        let ids = (0..songs.len()).filter(|n| Some(*n) != after).map(id);
        let beat = |id: &Uuid| {
            let (tempo, key, _) = at(id);
            Some(Beat {
                tempo: Some(tempo).filter(|tempo| *tempo > 0.0),
                key: fifths(key),
            })
        };
        let artist = |a: &Uuid| id(at(a).2);
        let apart = |a: &Uuid, b: &Uuid| at(a).2 != at(b).2;
        chain(after.map(id), ids.collect(), beat, apart, artist)
            .into_iter()
            .map(|id| id.as_u128() as usize - 1)
            .collect()
    }

    #[test]
    fn keys_have_their_place_on_the_circle() {
        assert_eq!(fifths("C major"), Some(0));
        assert_eq!(fifths("A minor"), Some(0));
        assert_eq!(fifths("G major"), Some(1));
        assert_eq!(fifths("F major"), Some(11));
        assert_eq!(fifths("H major"), None);
    }

    #[test]
    fn songs_that_fit_follow_each_other() {
        let songs = [
            (128.0, "C major", 1),
            (90.0, "C major", 2),
            (0.0, "", 3),
            (131.0, "F# major", 4),
            (64.0, "G major", 5),
            (126.0, "A minor", 6),
        ];
        // Half the tempo fits, a clash of keys comes later, and a song that is
        // not measured is not thrown out.
        assert_eq!(order(Some(0), &songs), [4, 5, 3, 1, 2]);
        // Without a song before them the first one stays the first.
        assert_eq!(order(None, &songs)[0], 0);
    }

    #[test]
    fn the_same_artist_does_not_follow_itself_for_a_tempo() {
        let songs = [
            (120.0, "C major", 1),
            (120.0, "C major", 1),
            (80.0, "C major", 2),
            (120.0, "C major", 1),
            (81.0, "C major", 3),
        ];
        let found = order(None, &songs);
        assert!(
            found
                .windows(2)
                .all(|two| songs[two[0]].2 != songs[two[1]].2)
        );
        let mut all = found.clone();
        all.sort_unstable();
        assert_eq!(all, [0, 1, 2, 3, 4]);
    }
}
