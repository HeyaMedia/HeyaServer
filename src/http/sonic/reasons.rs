//! Why a song is in a mix: what the draw weighed most, as a short code with at
//! most a name or two. The client says it in its own language.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Utc};
use sqlx::PgConnection;

use super::mixes::Track;
use super::*;
use crate::http::say::{Say, SayValue};

/// Plays from which a song counts as often played.
const OFTEN: i32 = 5;
/// Days after which a song counts as long not heard.
const LONG_AGO: f32 = 180.0;

/// A reason as it is kept beside the song.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Reason {
    pub(super) code: &'static str,
    /// The values of the code, in the order of [`CODES`].
    pub(super) about: Vec<String>,
}

/// Every reason with the names of its values. A year is sent as a number.
const CODES: [(&str, &[&str]); 20] = [
    ("song_loved", &[]),
    ("song_liked", &[]),
    ("song_backed", &[]),
    ("song_played_often", &[]),
    ("song_played", &[]),
    ("song_this_time", &[]),
    ("song_last_played", &["year"]),
    ("song_not_heard_lately", &[]),
    ("song_like", &["song", "artist"]),
    ("song_like_artist", &["artist"]),
    ("song_by_artist", &["artist"]),
    ("song_missed", &["artist"]),
    ("song_just_added", &[]),
    ("song_genre", &["genre"]),
    ("song_mood", &["mood"]),
    ("song_style", &["style"]),
    ("song_decade", &["decade"]),
    ("song_both_play", &["person"]),
    ("song_you_play", &[]),
    ("song_from_person", &["person"]),
];

impl Reason {
    pub(super) fn plain(code: &'static str) -> Self {
        Self {
            code,
            about: Vec::new(),
        }
    }

    pub(super) fn one(code: &'static str, value: impl Into<String>) -> Self {
        Self {
            code,
            about: vec![value.into()],
        }
    }
}

/// What a kept reason says. None for a code that this server does not know.
pub(super) fn said(code: &str, about: &[String]) -> Option<Say> {
    let (code, names) = CODES.into_iter().find(|(known, _)| *known == code)?;
    if about.len() != names.len() {
        return None;
    }
    let mut say = Say::plain(code);
    for (name, value) in names.iter().zip(about) {
        let value = match *name {
            "year" | "decade" => SayValue::Number(value.parse().ok()?),
            _ => SayValue::Text(value.clone()),
        };
        say.values.insert(name, value);
    }
    Some(say)
}

/// What an account did with a song.
pub(super) struct Heard {
    pub(super) loved: bool,
    pub(super) liked: bool,
    /// Its album or artist has a thumbs up.
    pub(super) backed: bool,
    pub(super) plays: i32,
    /// Days since it was last played.
    pub(super) age: Option<f32>,
}

impl Heard {
    /// The strongest thing that speaks for the song, or None when the account
    /// has said and heard too little of it.
    pub(super) fn reason(&self, now: DateTime<Utc>) -> Option<Reason> {
        if self.loved {
            return Some(Reason::plain("song_loved"));
        }
        if self.liked {
            return Some(Reason::plain("song_liked"));
        }
        if let Some(days) = self.age.filter(|days| *days >= LONG_AGO) {
            return Some(long_ago(days, now));
        }
        if self.plays >= OFTEN {
            return Some(Reason::plain("song_played_often"));
        }
        self.backed.then(|| Reason::plain("song_backed"))
    }
}

/// The year it was last played, or that it has not been for a while.
pub(super) fn long_ago(days: f32, now: DateTime<Utc>) -> Reason {
    let then = now - chrono::Duration::days(days as i64);
    if then.year() < now.year() {
        Reason::one("song_last_played", then.year().to_string())
    } else {
        Reason::plain("song_not_heard_lately")
    }
}

/// For each of these files, the one among `known` that sounds most like it.
pub(super) async fn closest(
    conn: &mut PgConnection,
    files: &[Uuid],
    known: &[&Track],
) -> Result<HashMap<Uuid, Uuid>, ApiError> {
    let of: HashMap<Uuid, Uuid> = known
        .iter()
        .map(|track| (track.file_id, track.id))
        .collect();
    let mut all: Vec<Uuid> = files.to_vec();
    all.extend(of.keys());
    all.sort_unstable();
    all.dedup();
    let sounds: HashMap<Uuid, Vec<f32>> = mixes::embeddings(conn, &all)
        .await?
        .into_iter()
        .filter_map(|(file, vector)| Some((file, search::normalize(vector)?)))
        .collect();
    Ok(files
        .iter()
        .filter_map(|file| {
            let sound = sounds.get(file)?;
            let (near, _) = of
                .iter()
                .filter(|(other, _)| *other != file)
                .filter_map(|(other, id)| Some((*id, search::cosine(sound, sounds.get(other)?))))
                .filter(|(_, score)| *score >= search::MIN_SIMILARITY)
                .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))?;
            Some((*file, near))
        })
        .collect())
}

/// The titles of songs and the names of their artists.
pub(super) async fn names(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, (String, String)>, ApiError> {
    Ok(sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT t.id, t.display_title, r.display_title FROM entities t
         JOIN entities a ON a.id = t.parent_id JOIN entities r ON r.id = a.parent_id
         WHERE t.id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|(id, title, artist)| (id, (title, artist)))
    .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strongest_reason_is_said() {
        let now = "2026-12-27T12:00:00Z".parse().unwrap();
        let heard = |loved, liked, backed, plays, age| Heard {
            loved,
            liked,
            backed,
            plays,
            age,
        };
        let code = |heard: Heard| heard.reason(now).map(|reason| reason.code);
        assert_eq!(
            code(heard(true, true, true, 9, Some(400.0))),
            Some("song_loved")
        );
        assert_eq!(code(heard(false, true, true, 9, None)), Some("song_liked"));
        assert_eq!(
            code(heard(false, false, false, 9, Some(2.0))),
            Some("song_played_often")
        );
        assert_eq!(
            code(heard(false, false, true, 1, Some(2.0))),
            Some("song_backed")
        );
        assert_eq!(code(heard(false, false, false, 1, Some(2.0))), None);
        assert_eq!(
            code(heard(false, false, false, 9, Some(200.0))),
            Some("song_not_heard_lately")
        );
        let old = heard(false, false, false, 9, Some(800.0))
            .reason(now)
            .unwrap();
        assert_eq!(
            serde_json::json!(said(old.code, &old.about)),
            serde_json::json!({"code": "song_last_played", "values": {"year": 2024}})
        );
        assert_eq!(said("song_like", &["one".into()]), None);
        assert_eq!(said("gone", &[]), None);
    }
}
