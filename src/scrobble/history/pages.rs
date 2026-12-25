//! Reads the pages of a listening service from the newest to the oldest.
//! Each listen is taken once, also where two pages meet, and two reports of
//! one listen become one.
use super::{Heard, kept_name, key_of};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

/// Two reports so close, in seconds, are the same moment.
const SAME_MOMENT: i64 = 15;
/// Reports of longer songs are compared by their moment only.
const LONGEST_MS: i64 = 60 * 60 * 1000;
/// The oldest listens of a page wait for the next one, because an earlier
/// report of the same listen can be there. In seconds.
const WAIT: i64 = 2 * 60 * 60;

/// One listen as the service gives it.
pub(crate) struct Entry {
    pub(crate) at: Option<i64>,
    /// The whole entry, to know it again on the next page.
    pub(crate) key: String,
    /// None when it has no artist, title or time that can be read.
    pub(crate) heard: Option<Heard>,
}

/// What two reports must share to be of one listen.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) enum Song {
    Here(Uuid),
    Outside(String, String),
}

impl Song {
    pub(super) fn outside(listen: &Heard) -> Self {
        Self::Outside(key_of(&listen.artist), key_of(&listen.title))
    }
}

#[derive(Serialize, Deserialize)]
struct Report {
    at: i64,
    song: Song,
    length_ms: Option<i64>,
    /// Taken from here when it is given on. The report stays a while, because
    /// its neighbours are judged by it.
    heard: Option<Heard>,
}

/// What one page brought. The listens can be from the page before.
#[derive(Default)]
pub(super) struct Taken {
    pub(super) read: usize,
    pub(super) unreadable: u64,
    pub(super) repeated: u64,
    pub(super) listens: Vec<Heard>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Pages {
    /// The service is asked for listens before this second.
    pub(super) before: i64,
    /// The entries of the last page that the next one can hold too.
    border: HashSet<String>,
    waiting: Vec<Report>,
}

fn readable(listen: &Heard) -> bool {
    // A time that the database may not hold would stop the import.
    listen.at.timestamp() > 0
        && listen.at <= Utc::now() + chrono::Duration::days(1)
        && kept_name(&listen.artist).is_some()
        && kept_name(&listen.title).is_some()
}

impl Pages {
    pub(super) fn new() -> Self {
        Self {
            before: Utc::now().timestamp() + 1,
            border: HashSet::new(),
            waiting: Vec::new(),
        }
    }

    /// Take a page. True when another one is to be asked for.
    pub(super) fn take(
        &mut self,
        entries: Vec<Entry>,
        song: impl Fn(&Heard) -> (Song, Option<i64>),
    ) -> (Taken, bool) {
        let mut taken = Taken::default();
        let Some(oldest) = entries.iter().filter_map(|entry| entry.at).min() else {
            // Entries without any time cannot lead to an older page.
            taken.read = entries.len();
            taken.unreadable = entries.len() as u64;
            self.give(&mut taken, i64::MIN);
            return (taken, false);
        };
        let last = std::mem::take(&mut self.border);
        let mut fresh = false;
        for entry in entries {
            // A service that counts the asked second in gives it again.
            let near = entry.at.is_none_or(|at| at <= oldest + 1);
            let known = last.contains(&entry.key);
            if near {
                self.border.insert(entry.key);
            }
            if known || entry.at.is_some_and(|at| at > self.before) {
                continue;
            }
            fresh = true;
            taken.read += 1;
            match entry.heard.filter(readable) {
                Some(heard) => {
                    let (song, length_ms) = song(&heard);
                    self.waiting.push(Report {
                        at: heard.at.timestamp(),
                        song,
                        length_ms,
                        heard: Some(heard),
                    });
                }
                None => taken.unreadable += 1,
            }
        }
        // The rest of the oldest second can be on the next page. Nothing new
        // means that the second is read, or that it fills a page by itself. A
        // service that counts the asked second in is then asked for the one
        // before. One that answers with later listens would never end.
        let next = if fresh {
            oldest + 1
        } else if oldest == self.before {
            oldest - 1
        } else {
            oldest
        };
        let more = fresh || next < self.before;
        if !fresh {
            self.border.extend(last);
        }
        self.before = next;
        self.give(&mut taken, if more { oldest + WAIT } else { i64::MIN });
        (taken, more)
    }

    /// Give on the listens from this second on, without their repeats.
    fn give(&mut self, taken: &mut Taken, from: i64) {
        self.waiting.sort_by_key(|report| report.at);
        let repeated = repeats(&self.waiting);
        for (report, repeated) in self.waiting.iter_mut().zip(repeated) {
            if report.at < from {
                continue;
            }
            match report.heard.take() {
                Some(_) if repeated => taken.repeated += 1,
                Some(heard) => taken.listens.push(heard),
                None => {}
            }
        }
        self.waiting
            .retain(|report| report.at < from.saturating_add(SAME_MOMENT + 1));
    }
}

/// Which reports, the oldest first, tell of a listen that an earlier one told
/// of. Two programs can report one listen: one as the song begins, another at
/// the same moment, at half of the song, or at its end. At the end another song
/// begins, which tells it from a song that is played again. A song that was
/// stopped and begun again stays two listens. Three reports are one listen: each
/// is compared with the first.
fn repeats(reports: &[Report]) -> Vec<bool> {
    let other = |song: &Song, from: i64, to: i64| {
        let start = reports.partition_point(|report| report.at < from);
        reports[start..]
            .iter()
            .take_while(|report| report.at <= to)
            .any(|report| report.song != *song)
    };
    let mut firsts: Vec<usize> = Vec::new();
    reports
        .iter()
        .enumerate()
        .map(|(index, report)| {
            firsts.retain(|&first| report.at - reports[first].at <= WAIT);
            let known = firsts
                .iter()
                .position(|&first| reports[first].song == report.song);
            if let Some(known) = known {
                let first = reports[firsts[known]].at;
                let apart = report.at - first;
                let part = |percent: i64, length: i64| length * percent / 100;
                let length = report.length_ms.filter(|ms| *ms <= LONGEST_MS);
                let same = apart <= SAME_MOMENT
                    || length.is_some_and(|length| {
                        let ms = apart * 1000;
                        (part(44, length)..part(62, length)).contains(&ms)
                            && !other(
                                &report.song,
                                first + SAME_MOMENT + 1,
                                report.at - SAME_MOMENT - 1,
                            )
                            || (part(93, length)..=part(110, length)).contains(&ms)
                                && other(
                                    &report.song,
                                    report.at - SAME_MOMENT,
                                    report.at + SAME_MOMENT,
                                )
                    });
                if same {
                    return true;
                }
                firsts.swap_remove(known);
            }
            firsts.push(index);
            false
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    const START: i64 = 1_600_000_000;

    fn heard(at: i64, title: &str) -> Heard {
        Heard {
            at: DateTime::from_timestamp(at, 0).unwrap(),
            artist: "Artist".into(),
            album: None,
            title: title.into(),
            recording: None,
            duration_ms: Some(200_000),
        }
    }

    fn entry(at: i64, title: &str) -> Entry {
        Entry {
            at: Some(at),
            key: format!("{at} {title}"),
            heard: Some(heard(at, title)),
        }
    }

    /// Read all listens from a service with small pages, the newest first.
    /// Gives what was kept, and how many were read, repeated and unreadable.
    fn read(
        listens: &[(i64, &str)],
        size: usize,
        inclusive: bool,
    ) -> (Vec<(i64, String)>, [u64; 3]) {
        let mut listens = listens.to_vec();
        listens.sort_by_key(|(at, _)| -at);
        let (mut pages, mut kept, mut sums) = (Pages::new(), Vec::new(), [0; 3]);
        for _ in 0..1000 {
            let page = listens
                .iter()
                .filter(|(at, _)| *at < pages.before + i64::from(inclusive))
                .take(size)
                .map(|(at, title)| entry(*at, title))
                .collect();
            let (taken, more) =
                pages.take(page, |listen| (Song::outside(listen), listen.duration_ms));
            sums[0] += taken.read as u64;
            sums[1] += taken.repeated;
            sums[2] += taken.unreadable;
            kept.extend(
                taken
                    .listens
                    .into_iter()
                    .map(|listen| (listen.at.timestamp() - START, listen.title)),
            );
            if !more {
                kept.sort();
                assert_eq!(sums[0], kept.len() as u64 + sums[1] + sums[2]);
                return (kept, sums);
            }
        }
        panic!("the import does not end");
    }

    fn titles(listens: &[(i64, &str)]) -> Vec<(i64, String)> {
        let listens: Vec<_> = listens.iter().map(|(at, t)| (START + at, *t)).collect();
        let whole = read(&listens, 1000, false).0;
        // Where the pages end makes no difference.
        for size in [2, 3, 5] {
            assert_eq!(read(&listens, size, false).0, whole, "pages of {size}");
            assert_eq!(read(&listens, size, true).0, whole, "pages of {size}");
        }
        whole
    }

    fn times(listens: &[(i64, &str)]) -> Vec<i64> {
        titles(listens).into_iter().map(|(at, _)| at).collect()
    }

    #[test]
    fn a_page_can_end_inside_a_second() {
        let names: Vec<String> = (0..40).map(|n| format!("Song {n}")).collect();
        let listens: Vec<(i64, &str)> = names
            .iter()
            .enumerate()
            .map(|(n, name)| (START + n as i64 / 3 * 5000, name.as_str()))
            .collect();
        for size in [4, 5, 7, 100] {
            for inclusive in [false, true] {
                let (kept, [read, ..]) = read(&listens, size, inclusive);
                assert_eq!((kept.len(), read), (40, 40), "pages of {size}");
            }
        }
    }

    #[test]
    fn a_second_that_fills_a_page_ends_all_the_same() {
        let listens = [
            (START, "A"),
            (START, "B"),
            (START, "C"),
            (START - 9000, "D"),
        ];
        for inclusive in [false, true] {
            let (kept, _) = read(&listens, 2, inclusive);
            assert!(kept.contains(&(-9000, "D".into())), "{kept:?}");
        }
    }

    #[test]
    fn a_service_that_always_gives_the_same_page_ends() {
        let mut pages = Pages::new();
        let song = |listen: &Heard| (Song::outside(listen), None);
        let mut kept = 0;
        for _ in 0..10 {
            let (taken, more) = pages.take(vec![entry(START, "A"), entry(START, "B")], song);
            kept += taken.listens.len();
            if !more {
                assert_eq!(kept, 2);
                return;
            }
        }
        panic!("the import does not end");
    }

    #[test]
    fn two_songs_of_one_second_are_two_listens() {
        assert_eq!(times(&[(0, "A"), (0, "B"), (0, "A")]), [0, 0]);
    }

    #[test]
    fn reports_of_one_listen_are_one() {
        // At the start, the half and the end of songs of 200 seconds.
        let listens = [
            (0, "A"),
            (1, "A"),
            (100, "A"),
            (201, "A"),
            (203, "B"),
            (303, "B"),
            (403, "B"),
            (403, "C"),
        ];
        assert_eq!(
            titles(&listens),
            [(0, "A".into()), (203, "B".into()), (403, "C".into())]
        );
    }

    #[test]
    fn a_song_that_is_played_again_stays_two_listens() {
        // On repeat, begun again before its half, and after another song.
        assert_eq!(times(&[(0, "A"), (200, "A"), (400, "A")]), [0, 200, 400]);
        assert_eq!(times(&[(0, "A"), (50, "A")]), [0, 50]);
        assert_eq!(times(&[(0, "A"), (50, "B"), (100, "A")]), [0, 50, 100]);
    }

    #[test]
    fn an_entry_without_a_name_or_time_is_counted() {
        let mut nameless = entry(START, "");
        let mut timeless = entry(START, "A");
        timeless.at = None;
        timeless.heard = None;
        timeless.key = "timeless".into();
        nameless.key = "nameless".into();
        let mut pages = Pages::new();
        let song = |listen: &Heard| (Song::outside(listen), None);
        let (taken, more) = pages.take(vec![nameless, timeless, entry(START - 1, "B")], song);
        assert_eq!((taken.read, taken.unreadable, more), (3, 2, true));
        let (taken, _) = pages.take(Vec::new(), song);
        assert_eq!((taken.read, taken.listens.len()), (0, 1));
    }
}
