//! What a run that comes in makes of the last agreed state, the list here and
//! the list there. The order follows the other side. A song added here stays,
//! after the song that it followed. A song removed here stays removed.
use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::{
    matching::{Match, Proof},
    plex::Entry,
};

/// A run that would remove more than this waits for a person, or more than a
/// quarter of the list.
const MAX_REMOVED: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum State {
    Found,
    Unsure,
    #[default]
    Missing,
    RemovedHere,
    LeftOut,
    /// Added here to a followed ListenBrainz playlist.
    AddedHere,
}

impl State {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Found => "found",
            Self::Unsure => "unsure",
            Self::Missing => "missing",
            Self::RemovedHere => "removed_here",
            Self::LeftOut => "left_out",
            Self::AddedHere => "added_here",
        }
    }

    pub(crate) fn parse(name: &str) -> Self {
        match name {
            "found" => Self::Found,
            "unsure" => Self::Unsure,
            "removed_here" => Self::RemovedHere,
            "left_out" => Self::LeftOut,
            "added_here" => Self::AddedHere,
            _ => Self::Missing,
        }
    }
}

/// One entry of the other side and what became of it here.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Item {
    pub(crate) entry: Entry,
    /// Null while missing. A title that was deleted here leaves a found item
    /// without one, which counts as missing, never as removed by the person.
    pub(crate) entity: Option<Uuid>,
    pub(crate) state: State,
    pub(crate) proof: Option<Proof>,
}

impl Item {
    pub(crate) fn new(entry: Entry, found: &Match) -> Self {
        let (entity, state, proof) = match found {
            Match::Found(id, proof) => (Some(*id), State::Found, Some(*proof)),
            Match::Unsure(_) => (None, State::Unsure, None),
            Match::Missing => (None, State::Missing, None),
        };
        Self {
            entry,
            entity,
            state,
            proof,
        }
    }

    /// Whether the list here should hold the title.
    pub(crate) fn held(&self) -> Option<Uuid> {
        self.entity
            .filter(|_| matches!(self.state, State::Found | State::AddedHere))
    }
}

/// What names an entry from one run to the next: its number in the list there,
/// or else the title and how often it came before.
fn keys<'a>(entries: impl Iterator<Item = &'a Entry>) -> Vec<(String, usize)> {
    let mut times: HashMap<&str, usize> = HashMap::new();
    entries
        .map(|entry| match &entry.entry {
            Some(number) => (format!("entry:{number}"), 0),
            None => {
                let seen = times.entry(&entry.item).or_default();
                *seen += 1;
                (entry.item.clone(), *seen)
            }
        })
        .collect()
}

pub(crate) struct Merged {
    pub(crate) items: Vec<Item>,
    /// The songs of the list here, in order.
    pub(crate) songs: Vec<Uuid>,
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

impl Merged {
    /// Whether a person has to accept the removals. `held` is how long the list
    /// here was.
    pub(crate) fn large_removal(&self, held: usize) -> bool {
        self.removed > MAX_REMOVED || self.removed * 4 > held
    }
}

/// `base` is the state of the last run, `local` the songs of the list now and
/// `remote` the entries there with the title that was matched for each.
pub(crate) fn merge(base: &[Item], local: &[Uuid], remote: Vec<Item>) -> Merged {
    // Which songs of the list the last state accounts for.
    let mut free: HashMap<Uuid, Vec<usize>> = HashMap::new();
    for (at, song) in local.iter().enumerate().rev() {
        free.entry(*song).or_default().push(at);
    }
    let mut used = vec![false; local.len()];
    let base_keys = keys(base.iter().map(|item| &item.entry));
    // For each found item of the last state, whether the list still has it.
    let present: Vec<bool> = base
        .iter()
        .map(|item| {
            let at = item.held().and_then(|song| free.get_mut(&song)?.pop());
            if let Some(at) = at {
                used[at] = true;
            }
            at.is_some()
        })
        .collect();
    let before: HashMap<&(String, usize), usize> = base_keys.iter().zip(0..).collect();

    let mut added = 0;
    let remote_keys = keys(remote.iter().map(|item| &item.entry));
    let items: Vec<Item> = remote
        .into_iter()
        .zip(&remote_keys)
        .map(|(mut item, key)| {
            let Some(&at) = before.get(key) else {
                added += usize::from(item.held().is_some());
                return item;
            };
            let old = &base[at];
            match old.state {
                State::LeftOut | State::RemovedHere => {
                    item.state = old.state;
                    item.entity = old.entity;
                    item.proof = old.proof;
                }
                State::Found if old.entity.is_some() => {
                    item.entity = old.entity;
                    item.proof = old.proof;
                    item.state = if present[at] {
                        State::Found
                    } else {
                        State::RemovedHere
                    };
                }
                // Missing or unsure before, or its title was deleted here.
                _ => added += usize::from(item.held().is_some()),
            }
            item
        })
        .collect();
    // Entries that are gone there take their songs with them.
    let kept: HashSet<&(String, usize)> = remote_keys.iter().collect();
    let removed = base_keys
        .iter()
        .zip(&present)
        .filter(|(key, present)| **present && !kept.contains(key))
        .count();

    // A song added here that the other side now has too is one song, not two.
    let mut new_songs: HashMap<Uuid, usize> = HashMap::new();
    for (item, key) in items.iter().zip(&remote_keys) {
        let agreed = before.get(key).is_some_and(|&at| present[at]);
        if let Some(song) = item.held().filter(|_| !agreed) {
            *new_songs.entry(song).or_default() += 1;
        }
    }
    let mut songs: Vec<Uuid> = items.iter().filter_map(Item::held).collect();
    // The other songs of the list were added here.
    let mut previous: Option<Uuid> = None;
    for (at, &song) in local.iter().enumerate() {
        let taken = used[at]
            || new_songs.get_mut(&song).is_some_and(|left| {
                let take = *left > 0;
                *left = left.saturating_sub(1);
                take
            });
        if !taken {
            let place = previous
                .and_then(|previous| songs.iter().rposition(|&other| other == previous))
                .map_or(0, |found| found + 1);
            songs.insert(place, song);
        }
        if songs.contains(&song) {
            previous = Some(song);
        }
    }
    Merged {
        items,
        songs,
        added,
        removed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(number: u128) -> Uuid {
        Uuid::from_u128(number)
    }

    /// An entry `number` of the list there, matched to the song of that number.
    fn there(number: u128) -> Item {
        let entry = Entry {
            item: number.to_string(),
            entry: Some(format!("e{number}")),
            ..Entry::default()
        };
        Item::new(entry, &Match::Found(song(number), Proof::Path))
    }

    fn songs(numbers: &[u128]) -> Vec<Uuid> {
        numbers.iter().copied().map(song).collect()
    }

    #[test]
    fn follows_the_order_there_and_keeps_what_was_done_here() {
        let base = [there(1), there(2), there(3)];
        // Here 2 was removed and 9 added after 1.
        let there_now = vec![there(3), there(1), there(2), there(4)];
        let merged = merge(&base, &songs(&[1, 9, 3]), there_now);
        assert_eq!(merged.songs, songs(&[3, 1, 9, 4]));
        assert_eq!(merged.items[2].state, State::RemovedHere);
        assert_eq!((merged.added, merged.removed), (1, 0));
        // It stays removed on the next run.
        let next = merge(&merged.items, &merged.songs, vec![there(2), there(3)]);
        assert_eq!(next.songs, songs(&[3, 9]));
        assert_eq!(next.removed, 2);
    }

    #[test]
    fn an_entry_twice_stays_twice() {
        let twice = || {
            let mut second = there(1);
            second.entry.entry = Some("again".into());
            vec![there(1), second]
        };
        let first = merge(&[], &[], twice());
        assert_eq!(first.songs, songs(&[1, 1]));
        let next = merge(&first.items, &first.songs, twice());
        assert_eq!(next.songs, songs(&[1, 1]));
        assert_eq!((next.added, next.removed), (0, 0));
    }

    #[test]
    fn a_title_deleted_here_is_missing_and_comes_back() {
        let mut base = vec![there(1), there(2)];
        base[1].entity = None;
        let mut gone = there(2);
        gone.entity = None;
        gone.state = State::Missing;
        let merged = merge(&base, &songs(&[1]), vec![there(1), gone]);
        assert_eq!(merged.items[1].state, State::Missing);
        let back = merge(&merged.items, &merged.songs, vec![there(1), there(2)]);
        assert_eq!(back.songs, songs(&[1, 2]));
    }

    #[test]
    fn a_song_of_the_list_is_not_doubled_by_its_first_run() {
        let merged = merge(&[], &songs(&[7, 2]), vec![there(1), there(2)]);
        assert_eq!(merged.songs, songs(&[7, 1, 2]));
    }

    #[test]
    fn a_large_removal_waits() {
        let base: Vec<Item> = (1..=8).map(there).collect();
        let local = songs(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let two = merge(&base, &local, (1..=6).map(there).collect());
        assert!(!two.large_removal(local.len()));
        let three = merge(&base, &local, (1..=5).map(there).collect());
        assert!(three.large_removal(local.len()));
    }
}
