//! What a run of a list that is also written to the other side does with both
//! lists. It reads and writes nothing.
//!
//! Nothing is taken from the other side unless the person removed it here: the
//! title still exists, the account may see it, its file is there, and the list
//! no longer holds it. A title that is missing, closed or gone for any other
//! reason stays there.
use std::collections::{HashMap, HashSet, VecDeque};

use uuid::Uuid;

use super::merge::{self, Item, State};

#[derive(Clone, Debug)]
pub(crate) struct Slot {
    /// The entry that is there now.
    pub(crate) there: Option<Item>,
    /// The title that the list here holds at this place.
    pub(crate) song: Option<Uuid>,
    /// The title there that is added at this place.
    pub(crate) add: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Both lists afterwards, in order.
    pub(crate) slots: Vec<Slot>,
    /// Entries that are taken from the other side.
    pub(crate) delete: Vec<Item>,
    /// Titles new here that are not known there. They stay here only.
    pub(crate) unknown: Vec<Uuid>,
    /// Titles that the list here gets and loses.
    pub(crate) here_added: usize,
    pub(crate) here_removed: usize,
}

impl Plan {
    pub(crate) fn songs(&self) -> Vec<Uuid> {
        self.slots.iter().filter_map(|slot| slot.song).collect()
    }
}

/// Put each of `from` that `result` lacks after the nearest one before it.
fn weave(result: &mut Vec<usize>, from: &[usize]) {
    let mut held: HashSet<usize> = result.iter().copied().collect();
    for (at, &id) in from.iter().enumerate() {
        if !held.insert(id) {
            continue;
        }
        let place = from[..at]
            .iter()
            .rev()
            .find_map(|before| result.iter().position(|other| other == before))
            .map_or(0, |found| found + 1);
        result.insert(place, id);
    }
}

/// `base` is the state of the last run, `local` the titles of the list now,
/// `there` the entries on the other side. `usable` are the titles that the
/// account may see and that have their file. `known` says which title there is
/// a title here.
pub(crate) fn plan(
    base: &[Item],
    local: &[Uuid],
    there: Vec<Item>,
    usable: &HashSet<Uuid>,
    known: &HashMap<Uuid, String>,
) -> Plan {
    let mut items = merge::merge(base, local, there).items;
    let number = |item: &Item| item.entry.entry.clone().unwrap_or_default();
    let before: HashSet<String> = base.iter().map(number).collect();
    let present: HashSet<String> = items.iter().map(number).collect();
    let already: HashSet<String> = base
        .iter()
        .filter(|item| item.state == State::RemovedHere)
        .map(number)
        .collect();

    // Which place of the list here each entry there stands for.
    let mut free: HashMap<Uuid, VecDeque<usize>> = HashMap::new();
    for (at, song) in local.iter().enumerate() {
        free.entry(*song).or_default().push_back(at);
    }
    let mut place: Vec<Option<usize>> = vec![None; local.len()];
    let mut paired = vec![false; items.len()];
    for known_before in [true, false] {
        for (at, item) in items.iter().enumerate() {
            if paired[at] || before.contains(&number(item)) != known_before {
                continue;
            }
            if let Some(found) = item
                .held()
                .and_then(|song| free.get_mut(&song)?.pop_front())
            {
                place[found] = Some(at);
                paired[at] = true;
            }
        }
    }
    // Entries that the other side dropped take their title with them.
    let mut dropped: HashMap<Uuid, usize> = HashMap::new();
    for item in base.iter().filter(|item| !present.contains(&number(item))) {
        if let Some(song) = item.held() {
            *dropped.entry(song).or_default() += 1;
        }
    }

    let mut plan = Plan::default();
    let mut deleted = vec![false; items.len()];
    for (at, item) in items.iter_mut().enumerate() {
        if item.state != State::RemovedHere {
            continue;
        }
        if item.entity.is_some_and(|song| usable.contains(&song)) {
            deleted[at] = true;
            plan.delete.push(item.clone());
        } else if !already.contains(&number(item)) {
            // It left the list for another reason than the person.
            item.state = State::Missing;
            item.entity = None;
            item.proof = None;
        }
    }

    // The other places of the list here are new, unless the other side dropped
    // them. Ids below `items.len()` are entries there, the rest places here.
    let mut slots: HashMap<usize, Slot> = HashMap::new();
    let mut here = Vec::new();
    for (at, &song) in local.iter().enumerate() {
        if let Some(entry) = place[at] {
            here.push(entry);
            continue;
        }
        if let Some(left) = dropped.get_mut(&song).filter(|left| **left > 0) {
            *left -= 1;
            plan.here_removed += 1;
            continue;
        }
        let key = known.get(&song).filter(|_| usable.contains(&song));
        // There already, as an entry that was not matched or was left out.
        if let Some(entry) = key.and_then(|key| {
            (0..items.len()).find(|&at| !paired[at] && !deleted[at] && items[at].entry.item == *key)
        }) {
            paired[entry] = true;
            items[entry].entity = Some(song);
            items[entry].state = State::Found;
            here.push(entry);
            continue;
        }
        if key.is_none() {
            plan.unknown.push(song);
        }
        let id = items.len() + at;
        slots.insert(
            id,
            Slot {
                there: None,
                song: Some(song),
                add: key.cloned(),
            },
        );
        here.push(id);
    }
    for (at, item) in items.iter().enumerate() {
        if !deleted[at] {
            plan.here_added += usize::from(!paired[at] && item.held().is_some());
            slots.insert(
                at,
                Slot {
                    song: item.held(),
                    there: Some(item.clone()),
                    add: None,
                },
            );
        }
    }

    // The order here wins when the person reordered, else the order there.
    let mut agreed: HashMap<Uuid, usize> = HashMap::new();
    for item in base {
        if let Some(song) = item.held() {
            *agreed.entry(song).or_default() += 1;
        }
    }
    let shared = |songs: Vec<Uuid>, mut times: HashMap<Uuid, usize>| -> Vec<Uuid> {
        songs
            .into_iter()
            .filter(|song| {
                times.get_mut(song).is_some_and(|left| {
                    let take = *left > 0;
                    *left = left.saturating_sub(1);
                    take
                })
            })
            .collect()
    };
    let mut held_here: HashMap<Uuid, usize> = HashMap::new();
    for song in local {
        *held_here.entry(*song).or_default() += 1;
    }
    let reordered = shared(local.to_vec(), agreed)
        != shared(base.iter().filter_map(Item::held).collect(), held_here);
    let entries: Vec<usize> = (0..items.len()).filter(|&at| !deleted[at]).collect();
    let (mut order, other) = if reordered {
        (here, entries)
    } else {
        (entries, here)
    };
    weave(&mut order, &other);
    plan.slots = order
        .into_iter()
        .filter_map(|id| slots.remove(&id))
        .collect();
    plan
}

/// The positions of `order` that may stay where they are: the longest run of
/// them that rises. All others are moved.
pub(crate) fn staying(order: &[usize]) -> HashSet<usize> {
    // The smallest last value of a rising run of each length, and the chain.
    let mut last: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; order.len()];
    for (at, &value) in order.iter().enumerate() {
        let length = last.partition_point(|&other| order[other] < value);
        before[at] = length.checked_sub(1).map(|shorter| last[shorter]);
        if length == last.len() {
            last.push(at);
        } else {
            last[length] = at;
        }
    }
    let mut stays = HashSet::new();
    let mut at = last.last().copied();
    while let Some(found) = at {
        stays.insert(order[found]);
        at = before[found];
    }
    stays
}

#[cfg(test)]
mod tests {
    use super::super::{
        matching::{Match, Proof},
        plex::Entry,
    };
    use super::*;

    fn song(number: u128) -> Uuid {
        Uuid::from_u128(number)
    }

    fn there(number: u128) -> Item {
        let entry = Entry {
            item: number.to_string(),
            entry: Some(format!("{number}")),
            ..Entry::default()
        };
        Item::new(entry, &Match::Found(song(number), Proof::Path))
    }

    fn unmatched(number: u128) -> Item {
        let mut item = there(number);
        item.entity = None;
        item.state = State::Missing;
        item
    }

    fn songs(numbers: &[u128]) -> Vec<Uuid> {
        numbers.iter().copied().map(song).collect()
    }

    fn all(numbers: &[u128]) -> HashSet<Uuid> {
        songs(numbers).into_iter().collect()
    }

    fn keys(numbers: &[u128]) -> HashMap<Uuid, String> {
        numbers
            .iter()
            .map(|&number| (song(number), number.to_string()))
            .collect()
    }

    /// The titles there afterwards.
    fn result(plan: &Plan) -> Vec<String> {
        plan.slots
            .iter()
            .filter_map(|slot| {
                slot.add
                    .clone()
                    .or_else(|| slot.there.as_ref().map(|item| item.entry.item.clone()))
            })
            .collect()
    }

    #[test]
    fn what_the_person_removed_and_added_here_goes_there() {
        let base = [there(1), there(2), there(3)];
        let plan = plan(
            &base,
            &songs(&[1, 9, 3, 8]),
            base.to_vec(),
            &all(&[1, 2, 3, 8, 9]),
            &keys(&[9]),
        );
        assert_eq!(plan.delete.len(), 1);
        assert_eq!(plan.delete[0].entry.item, "2");
        assert_eq!(result(&plan), ["1", "9", "3"]);
        // Eight is not known there and stays here only.
        assert_eq!(plan.unknown, songs(&[8]));
        assert_eq!(plan.songs(), songs(&[1, 9, 3, 8]));
    }

    #[test]
    fn a_title_that_is_missing_or_closed_is_never_taken_from_there() {
        let mut base = [there(1), there(2), there(3), unmatched(4)];
        base[2].entity = None; // Deleted here.
        // Two left the list but is closed to the account now.
        let plan = plan(
            &base,
            &songs(&[1]),
            base.to_vec(),
            &all(&[1]),
            &HashMap::new(),
        );
        assert!(plan.delete.is_empty());
        assert_eq!(result(&plan), ["1", "2", "3", "4"]);
    }

    #[test]
    fn a_reorder_here_wins_and_what_came_there_is_kept() {
        let base = [there(1), there(2), there(3), unmatched(4)];
        let now = vec![there(1), there(2), there(5), there(3), unmatched(4)];
        let plan = plan(
            &base,
            &songs(&[3, 1, 2]),
            now,
            &all(&[1, 2, 3, 5]),
            &HashMap::new(),
        );
        assert_eq!(result(&plan), ["3", "4", "1", "2", "5"]);
        assert_eq!(plan.songs(), songs(&[3, 1, 2, 5]));
        assert_eq!(plan.here_added, 1);
    }

    #[test]
    fn a_reorder_there_comes_here_and_a_drop_there_too() {
        let base = [there(1), there(2), there(3)];
        let plan = plan(
            &base,
            &songs(&[1, 2, 3]),
            vec![there(3), there(1)],
            &all(&[1, 2, 3]),
            &HashMap::new(),
        );
        assert!(plan.delete.is_empty());
        assert_eq!(plan.songs(), songs(&[3, 1]));
        assert_eq!(plan.here_removed, 1);
    }

    #[test]
    fn a_title_that_is_there_unmatched_is_not_added_twice() {
        let base = [there(1), unmatched(2)];
        let plan = plan(
            &base,
            &songs(&[1, 2]),
            base.to_vec(),
            &all(&[1, 2]),
            &keys(&[2]),
        );
        assert_eq!(result(&plan), ["1", "2"]);
        assert!(plan.slots.iter().all(|slot| slot.add.is_none()));
    }

    #[test]
    fn as_few_entries_move_as_can() {
        assert_eq!(staying(&[0, 1, 2]).len(), 3);
        assert_eq!(staying(&[2, 0, 1]), HashSet::from([0, 1]));
        assert!(staying(&[]).is_empty());
    }
}
