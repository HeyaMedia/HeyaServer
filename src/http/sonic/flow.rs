//! The order of songs that are already chosen: those that a player can mix follow
//! each other. A listed mix also prefers such songs for its last places.
use std::collections::{HashMap, HashSet};

use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    super::ApiError,
    mixes::{self, Track},
    same_song::Song,
};

/// Songs that a small request chooses, to have an order to pick from.
pub(super) const BATCH: usize = 10;
/// The most songs that are looked at as a whole. It takes a moment to compute.
const WHOLE: usize = 64;
/// More candidates than places, so that a list can prefer songs that fit.
pub(super) const fn candidates(size: usize) -> usize {
    size + size / 2
}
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

    /// How far a change of the tempo goes, from 0 to 4. The nearest song is the
    /// best one where none fits.
    fn leap(self, other: Self) -> u32 {
        self.tempo.zip(other.tempo).map_or(2, |(a, b)| {
            let octaves = (a / b).log2();
            ((octaves - octaves.round()).abs() * 8.0) as u32
        })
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

/// What the order of a list needs to know about its songs.
pub(super) struct Flow(HashMap<Uuid, Known>);

struct Known {
    song: Song,
    artist: Uuid,
    beat: Beat,
}

impl Flow {
    pub(super) async fn of<'a>(
        conn: &mut PgConnection,
        tracks: impl IntoIterator<Item = &'a Track>,
    ) -> Result<Self, ApiError> {
        let tracks: Vec<_> = tracks.into_iter().collect();
        let files: Vec<_> = tracks.iter().map(|track| track.file_id).collect();
        // Steady beats are right more often than a tag, which often counts them
        // twice as fast. The analysis comes last: it can say two thirds.
        let beats: HashMap<Uuid, Beat> = sqlx::query_as::<_, (Uuid, Option<f32>, Option<String>)>(
            "SELECT x.id,coalesce(
                        CASE WHEN num_nonnulls(b.start_beat_ms,b.end_beat_ms)>0 THEN b.tempo_bpm END,
                        t.bpm::real,b.tempo_bpm,p.tempo_bpm),p.musical_key
             FROM unnest($1::uuid[]) x(id)
             LEFT JOIN file_tempo t ON t.file_id=x.id
             LEFT JOIN song_beats b ON b.file_id=x.id
             LEFT JOIN sonic_analysis p ON p.file_id=x.id",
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
        Ok(Self(
            tracks
                .into_iter()
                .map(|track| {
                    let known = Known {
                        song: track.song.clone(),
                        artist: track.artist,
                        beat: beats.get(&track.file_id).copied().unwrap_or_default(),
                    };
                    (track.id, known)
                })
                .collect(),
        ))
    }

    /// The songs of a list from more candidates, the best first. Most places go
    /// to the best. The last third goes to those of the next ones that can be
    /// mixed with songs that have the fewest others to be mixed with, so no
    /// list becomes one of a single tempo.
    pub(super) fn choose(&self, ids: Vec<Uuid>, size: usize) -> Vec<Uuid> {
        choose(ids, size, |id| {
            self.0.get(id).map(|known| known.beat).unwrap_or_default()
        })
    }

    /// Put the songs in an order that a player can mix, from `after` on, the
    /// song that plays before them. Without it the first song stays the first.
    pub(super) fn order(&self, after: Option<Uuid>, ids: Vec<Uuid>) -> Vec<Uuid> {
        if ids.len() + usize::from(after.is_some()) < 3
            || ids.iter().any(|id| !self.0.contains_key(id))
        {
            return ids;
        }
        // As when they were chosen: neither the same people twice in a row, nor
        // a cover beside the original.
        let apart = |a: &Uuid, b: &Uuid| match (self.0.get(a), self.0.get(b)) {
            (Some(a), Some(b)) => !a.song.same_title(&b.song) && !a.song.shares_people(&b.song),
            _ => true,
        };
        let beat = |id: &Uuid| self.0.get(id).map(|known| known.beat);
        let artist = |id: &Uuid| self.0.get(id).map_or(*id, |known| known.artist);
        let order = chain(after, ids, beat, apart, artist);
        // Of a small batch only the beginning may play, so there each next song
        // is the best one. A whole list is better looked at as a whole.
        if (BATCH + 1..=WHOLE).contains(&order.len()) {
            smooth(after, order, beat, apart, artist)
        } else {
            order
        }
    }
}

/// The order of songs of which only the IDs are known.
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
    let tracks = mixes::tracks(conn, user, &wanted).await?;
    Ok(Flow::of(conn, &tracks).await?.order(after, ids))
}

fn choose(ids: Vec<Uuid>, size: usize, beat: impl Fn(&Uuid) -> Beat) -> Vec<Uuid> {
    if ids.len() <= size {
        return ids;
    }
    let mut chosen = ids;
    let mut next = chosen.split_off(size - size / 3);
    let mut partners = vec![0_u32; chosen.len()];
    for at in 1..chosen.len() {
        for other in 0..at {
            if beat(&chosen[at]).apart(beat(&chosen[other])) == (false, false) {
                partners[at] += 1;
                partners[other] += 1;
            }
        }
    }
    while chosen.len() < size {
        let fits = |id: &Uuid, other: &Uuid| beat(id).apart(beat(other)) == (false, false);
        let gain = |id: &Uuid| -> f32 {
            let with = chosen.iter().zip(&partners);
            with.filter(|(other, _)| fits(id, other))
                .map(|(_, partners)| 1.0 / (1 + partners * partners) as f32)
                .sum()
        };
        // Of equals the better song stays before the others.
        let mut best = (0, 0.0);
        for (at, id) in next.iter().enumerate() {
            let gain = gain(id);
            if gain > best.1 {
                best = (at, gain);
            }
        }
        let id = next.remove(best.0);
        let mut own = 0;
        for (other, partners) in chosen.iter().zip(&mut partners) {
            if fits(&id, other) {
                *partners += 1;
                own += 1;
            }
        }
        chosen.push(id);
        partners.push(own);
    }
    chosen
}

/// Better the order as a whole, by moving and turning parts of it. The first
/// song stays, or the one before them.
fn smooth(
    after: Option<Uuid>,
    ids: Vec<Uuid>,
    beat: impl Fn(&Uuid) -> Option<Beat>,
    apart: impl Fn(&Uuid, &Uuid) -> bool,
    artist: impl Fn(&Uuid) -> Uuid,
) -> Vec<Uuid> {
    let songs: Vec<Uuid> = after.into_iter().chain(ids).collect();
    let artists: Vec<Uuid> = songs.iter().map(&artist).collect();
    // What stands between two songs, and whether a player can mix them.
    let joins: Vec<Vec<(u32, bool)>> = songs
        .iter()
        .map(|a| {
            songs
                .iter()
                .map(|b| {
                    let (x, y) = (beat(a).unwrap_or_default(), beat(b).unwrap_or_default());
                    let (tempo, key) = x.apart(y);
                    let tempos = if tempo { 10 + x.leap(y) } else { 0 };
                    let beside = if a != b && !apart(a, b) { 1000 } else { 0 };
                    (beside + tempos + u32::from(key) * 4, !tempo)
                })
                .collect()
        })
        .collect();
    let cost = |path: &[usize]| {
        let mut sum = 0;
        let mut clashes = 0;
        for (at, two) in path.windows(2).enumerate() {
            let (join, fits) = joins[two[0]][two[1]];
            sum += join;
            clashes = if fits { 0 } else { clashes + 1 };
            // Songs that fit nowhere are spread, not left in a heap.
            if clashes > 3 {
                sum += 15;
            }
            if at > 0 && artists[path[at - 1]] == artists[two[1]] {
                sum += 6;
            }
        }
        sum
    };
    let mut path: Vec<usize> = (0..songs.len()).collect();
    let mut least = cost(&path);
    let mut tried = path.clone();
    for _ in 0..12 {
        let before = least;
        let mut attempt = |change: &dyn Fn(&mut [usize]), path: &mut Vec<usize>| {
            tried.copy_from_slice(path);
            change(&mut tried);
            let found = cost(&tried);
            if found < least {
                least = found;
                path.copy_from_slice(&tried);
            }
        };
        for from in 1..path.len() {
            for to in from + 1..path.len() {
                attempt(&|path| path[from..=to].reverse(), &mut path);
                for part in 1..=3.min(to - from) {
                    attempt(&|path| path[from..=to].rotate_left(part), &mut path);
                    attempt(&|path| path[from..=to].rotate_right(part), &mut path);
                }
            }
        }
        if least == before {
            break;
        }
    }
    path.into_iter()
        .map(|at| songs[at])
        .skip(usize::from(after.is_some()))
        .collect()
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

    #[test]
    fn songs_that_fit_nowhere_are_not_left_in_a_heap() {
        // Six of each tempo, and six songs that were not measured.
        let songs: Vec<_> = (0..18)
            .map(|n| {
                let tempo = [100.0, 118.0, 0.0][n % 3];
                (tempo, "C major", n)
            })
            .collect();
        let at = |id: &Uuid| songs[id.as_u128() as usize - 1];
        let beat = |id: &Uuid| {
            let (tempo, key, _) = at(id);
            Some(Beat {
                tempo: Some(tempo).filter(|tempo| *tempo > 0.0),
                key: fifths(key),
            })
        };
        let heaped = order(None, &songs).into_iter().map(id).collect();
        let found: Vec<usize> = smooth(None, heaped, beat, |a, b| a != b, |id| *id)
            .into_iter()
            .map(|id| id.as_u128() as usize - 1)
            .collect();
        assert_eq!(found[0], 0);
        let unknown: Vec<bool> = found.iter().map(|&n| songs[n].0 == 0.0).collect();
        assert!(unknown.windows(5).all(|five| five.contains(&false)));
        let fits = found
            .windows(2)
            .filter(|two| songs[two[0]].0 == songs[two[1]].0);
        assert!(fits.filter(|two| songs[two[0]].0 > 0.0).count() >= 7);
        let mut all = found;
        all.sort_unstable();
        assert_eq!(all, (0..18).collect::<Vec<_>>());
    }

    #[test]
    fn the_last_places_go_to_songs_that_fit() {
        // The best six stay. Of the next ones the lonely 90 gets a partner
        // before the 128 gets a sixth.
        let tempos = [
            128.0, 128.0, 90.0, 128.0, 128.0, 128.0, 150.0, 128.0, 91.0, 70.0,
        ];
        let beat = |id: &Uuid| Beat {
            tempo: Some(tempos[id.as_u128() as usize - 1]),
            key: Some(0),
        };
        let found = choose((0..10).map(id).collect(), 8, beat);
        assert_eq!(found[..6], [0, 1, 2, 3, 4, 5].map(id));
        assert_eq!(found.len(), 8);
        assert!(found.contains(&id(8)));
        let few: Vec<_> = (0..5).map(id).collect();
        assert_eq!(choose(few.clone(), 8, beat), few);
    }
}
