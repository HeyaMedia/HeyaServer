//! The clock of a room, without a database: where the title is, when something
//! is due, and what a change makes of the state.

use chrono::{DateTime, TimeDelta, Utc};
use uuid::Uuid;

/// How far ahead a start is set, so that all begin at one time.
const LEAD_MUSIC: TimeDelta = TimeDelta::milliseconds(500);
const LEAD_VIDEO: TimeDelta = TimeDelta::seconds(2);
/// How long a room waits before a film starts, and when one stalls.
const WAIT_START: TimeDelta = TimeDelta::seconds(15);
const WAIT_STALL: TimeDelta = TimeDelta::seconds(20);
/// A room without anybody ends after this.
pub(super) const EMPTY: TimeDelta = TimeDelta::minutes(10);

#[derive(Clone, Debug, sqlx::FromRow)]
pub(super) struct Room {
    pub id: Uuid,
    pub host_id: Option<Uuid>,
    pub name: String,
    pub entry_id: Option<Uuid>,
    pub entry_position: i32,
    /// True as well while the room waits.
    pub playing: bool,
    pub place_ms: i64,
    pub place_at: DateTime<Utc>,
    pub waits_until: Option<DateTime<Utc>>,
    pub revision: i64,
    pub empty_since: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub(super) struct Entry {
    pub id: Uuid,
    pub position: i32,
    pub entity_id: Uuid,
    pub edition_label: Option<String>,
    pub duration_ms: i64,
    pub added_by: Option<Uuid>,
    pub music: bool,
}

impl Room {
    fn moves(&self) -> bool {
        self.playing && self.waits_until.is_none()
    }

    /// The place in the title at this time.
    pub fn place(&self, now: DateTime<Utc>) -> i64 {
        if self.moves() {
            self.place_ms + (now - self.place_at).num_milliseconds().max(0)
        } else {
            self.place_ms
        }
    }

    /// When the title ends, while it plays.
    pub fn ends_at(&self, entry: &Entry) -> Option<DateTime<Utc>> {
        let left = entry.duration_ms - self.place_ms;
        self.moves()
            .then(|| self.place_at + TimeDelta::milliseconds(left.max(0)))
    }

    /// Stay at the place that holds now.
    pub fn hold(&mut self, now: DateTime<Utc>) {
        (self.place_ms, self.place_at) = (self.place(now), now);
        self.playing = false;
        self.waits_until = None;
    }

    /// Play on from the place. A film waits first when somebody is not ready.
    pub fn begin(&mut self, entry: &Entry, all_ready: bool, now: DateTime<Utc>) {
        if self.place_ms >= entry.duration_ms {
            self.place_ms = 0;
        }
        self.playing = true;
        if entry.music || all_ready {
            let lead = if entry.music { LEAD_MUSIC } else { LEAD_VIDEO };
            (self.place_at, self.waits_until) = (now + lead, None);
        } else {
            (self.place_at, self.waits_until) = (now, Some(now + WAIT_START));
        }
    }

    /// Somebody's film stalled: all wait.
    pub fn stall(&mut self, now: DateTime<Utc>) {
        if self.moves() {
            (self.place_ms, self.place_at) = (self.place(now), now);
            self.waits_until = Some(now + WAIT_STALL);
        }
    }

    /// Go to another entry, at its start.
    pub fn go_to(&mut self, entry: &Entry) {
        self.entry_id = Some(entry.id);
        self.entry_position = entry.position;
        self.place_ms = 0;
        self.waits_until = None;
    }

    /// A song that follows one that ended begins when that one ended, so that
    /// there is no gap.
    pub fn follow(&mut self, entry: &Entry, ended: DateTime<Utc>) {
        self.go_to(entry);
        self.playing = true;
        self.place_at = ended;
    }

    /// The next time at which the server has to do something.
    pub fn due(&self, entry: Option<&Entry>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let play = if !self.playing {
            None
        } else if let Some(until) = self.waits_until {
            Some(until)
        } else {
            // The title was deleted while it played.
            entry.map_or(Some(now), |entry| self.ends_at(entry))
        };
        let empty = self.empty_since.map(|since| since + EMPTY);
        [play, empty].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_000 + seconds, 0).unwrap()
    }

    fn entry(music: bool, seconds: i64) -> Entry {
        Entry {
            id: Uuid::now_v7(),
            position: 3,
            entity_id: Uuid::nil(),
            edition_label: None,
            duration_ms: seconds * 1000,
            added_by: None,
            music,
        }
    }

    fn room() -> Room {
        Room {
            id: Uuid::nil(),
            host_id: None,
            name: "Party".into(),
            entry_id: None,
            entry_position: 0,
            playing: false,
            place_ms: 0,
            place_at: at(0),
            waits_until: None,
            revision: 1,
            empty_since: None,
        }
    }

    #[test]
    fn a_song_starts_ahead_and_the_next_one_without_a_gap() {
        let (mut room, song, next) = (room(), entry(true, 100), entry(true, 50));
        room.go_to(&song);
        room.begin(&song, false, at(0));
        assert_eq!(room.place(at(0)), 0, "not before its time");
        assert_eq!(room.place(at(10)), 9_500);
        let end = at(100) + LEAD_MUSIC;
        assert_eq!(room.due(Some(&song), at(0)), Some(end));
        room.follow(&next, end);
        assert_eq!((room.place(end), room.entry_position), (0, 3));
        assert_eq!(room.ends_at(&next), Some(end + TimeDelta::seconds(50)));
    }

    #[test]
    fn a_film_waits_for_all_and_when_one_stalls() {
        let (mut room, film) = (room(), entry(false, 100));
        room.go_to(&film);
        room.begin(&film, false, at(0));
        assert_eq!(room.due(Some(&film), at(0)), Some(at(15)));
        assert_eq!(room.place(at(9)), 0);
        room.begin(&film, true, at(10));
        assert_eq!(room.place(at(20)), 8_000);
        room.stall(at(20));
        assert_eq!((room.place(at(30)), room.playing), (8_000, true));
        assert_eq!(room.due(Some(&film), at(20)), Some(at(40)));
        room.stall(at(25));
        assert_eq!(room.waits_until, Some(at(40)), "a second one adds no time");
        room.hold(at(30));
        assert_eq!((room.place(at(90)), room.waits_until), (8_000, None));
        assert_eq!(room.due(Some(&film), at(30)), None);
    }

    #[test]
    fn play_after_the_end_starts_again() {
        let (mut room, song) = (room(), entry(true, 100));
        room.go_to(&song);
        room.place_ms = 100_000;
        room.begin(&song, true, at(0));
        assert_eq!(room.place_ms, 0);
    }

    #[test]
    fn an_empty_room_ends_and_a_deleted_title_is_left() {
        let (mut room, song) = (room(), entry(true, 3_600));
        room.empty_since = Some(at(0));
        assert_eq!(room.due(None, at(5)), Some(at(600)));
        room.begin(&song, true, at(0));
        assert_eq!(room.due(None, at(5)), Some(at(5)));
        assert_eq!(room.due(Some(&song), at(5)), Some(at(600)));
    }
}
