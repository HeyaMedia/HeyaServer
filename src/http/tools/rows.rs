//! Titles as a model reads them: short, with the ID that other tools take.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Caller, Found, Refusal};
use crate::{http::client, sonic};

/// How the kinds of the browse API are called here.
pub(super) fn kind(browse: &str) -> Option<&'static str> {
    Some(match browse {
        "track" => "song",
        "album" => "album",
        "artist" => "artist",
        "movie" => "film",
        "tv" | "anime" => "show",
        "season" => "season",
        "episode" => "episode",
        "book" => "book",
        "audiobook" => "audiobook",
        _ => return None,
    })
}

pub(super) fn id(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|id| Uuid::parse_str(id).ok())
}

/// The titles of a page of the browse API by ID.
pub(super) struct Titles<'a>(HashMap<Uuid, &'a Value>);

impl<'a> Titles<'a> {
    pub(super) fn of(page: &'a Value) -> Self {
        let items = page["items"].as_array().into_iter().flatten();
        Self(
            items
                .filter_map(|item| Some((id(&item["id"])?, item)))
                .collect(),
        )
    }

    pub(super) fn get(&self, id: Uuid) -> Option<&'a Value> {
        self.0.get(&id).copied()
    }

    /// The rows of these titles in their order, and what they are. A title that
    /// the page does not hold is left out.
    pub(super) fn rows(
        &self,
        ids: impl IntoIterator<Item = Uuid>,
        history: bool,
    ) -> (Vec<Value>, Vec<Found>) {
        ids.into_iter()
            .filter_map(|id| {
                let item = self.get(id)?;
                let kind = kind(item["kind"].as_str()?)?;
                Some((row(item, kind, history), Found { kind, id }))
            })
            .unzip()
    }
}

/// The IDs of one shelf of a page.
pub(super) fn shelf(page: &Value, name: &str) -> Vec<Uuid> {
    let ids = page["shelves"][name].as_array();
    ids.into_iter().flatten().filter_map(id).collect()
}

/// One title in a few words. What is not known is left out.
fn row(item: &Value, kind: &'static str, history: bool) -> Value {
    let mut row = Map::new();
    row.insert("id".into(), item["id"].clone());
    row.insert("kind".into(), kind.into());
    row.insert("title".into(), item["title"].clone());
    let mut put = |name: &str, value: &Value| {
        if !value.is_null() {
            row.insert(name.into(), value.clone());
        }
    };
    match kind {
        "song" => {
            put("artist", &item["creator"]);
            put("album", &item["parent_title"]);
        }
        "album" => put("artist", &item["creator"]),
        "season" => {
            put("show", &item["parent_title"]);
            put("season", &item["number"]);
        }
        "episode" => {
            put("show", &item["series_title"]);
            put("season", &item["season"]);
            put("episode", &item["number"]);
        }
        "book" | "audiobook" => put("author", &item["creator"]),
        _ => {}
    }
    put("year", &item["year"]);
    if let Some(ms) = item["duration_ms"].as_i64().filter(|ms| *ms > 0) {
        put("seconds", &json!((ms + 500) / 1000));
    } else if let Some(minutes) = item["runtime_minutes"].as_i64() {
        put("seconds", &json!(minutes * 60));
    }
    if matches!(kind, "film" | "show" | "album" | "artist") {
        let genres: Vec<_> = item["genres"]
            .as_array()
            .into_iter()
            .flatten()
            .take(4)
            .collect();
        if !genres.is_empty() {
            put("genres", &json!(genres));
        }
    }
    if matches!(kind, "film" | "show") {
        put("rating", &item["rating"]);
    }
    if history && matches!(kind, "film" | "show" | "season" | "episode") {
        put("watched", &item["watch_state"]);
    }
    Value::Object(row)
}

/// These songs with their artist and album, in this order.
pub(super) async fn songs(
    pool: &PgPool,
    caller: &Caller,
    ids: &[Uuid],
) -> Result<(Vec<Value>, Vec<Found>), Refusal> {
    let (mut rows, mut found) = (Vec::new(), Vec::new());
    // The function behind it takes a page at a time.
    for ids in ids.chunks(100) {
        let listed = client::listed_songs(pool, caller.session.user, ids.to_vec()).await?;
        let items = json!({ "items": listed.items });
        let (some, titles) = Titles::of(&items).rows(ids.iter().copied(), caller.history);
        for (row, title) in some.into_iter().zip(titles) {
            if title.kind == "song" {
                rows.push(row);
                found.push(title);
            }
        }
    }
    Ok((rows, found))
}

/// How a song sounds, as far as it is known.
#[derive(Clone, Default)]
pub(super) struct Sound {
    /// The tempo of steady beats, else that in the tags of the file, or the one
    /// of the music analysis. That goes last: of the files that have both, it is
    /// as in the tags for four of ten only.
    pub(super) tempo: Option<i32>,
    /// The measured key, such as `A minor`.
    pub(super) key: Option<String>,
    /// From 0, very calm, to 100.
    pub(super) energy: Option<i32>,
}

type Measured = (
    Uuid,
    Option<i32>,
    Option<String>,
    Option<Vec<String>>,
    Option<Vec<f32>>,
);

/// The sound of these songs. Energy is no measure of its own: it comes from the
/// scores for a relaxed, an aggressive and a party mood. Over a large library
/// classical music has about 10, ambient 30, trance 60 and hardcore 70.
pub(super) async fn sounds(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Sound>> {
    let rows: Vec<Measured> = sqlx::query_as(concat!(
        "SELECT DISTINCT ON (s.entity_id) s.entity_id,round(",
        sonic::beats::tempo!("b", "t", "p"),
        ")::int,p.musical_key,p.tags,p.tag_scores
         FROM entity_files s JOIN library_files f ON f.id=s.file_id AND f.status='ok'
         LEFT JOIN file_tempo t ON t.file_id=s.file_id
         LEFT JOIN song_beats b ON b.file_id=s.file_id
         LEFT JOIN sonic_analysis p ON p.file_id=s.file_id AND p.model_version=$2
         WHERE s.entity_id=ANY($1)
         ORDER BY s.entity_id,p.tags IS NULL,t.bpm IS NULL,s.file_id"
    ))
    .bind(ids)
    .bind(sonic::VERSION)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, tempo, key, tags, scores)| {
            let energy = energy(&tags.unwrap_or_default(), &scores.unwrap_or_default());
            (id, Sound { tempo, key, energy })
        })
        .collect())
}

fn energy(tags: &[String], scores: &[f32]) -> Option<i32> {
    let score = |name: &str| {
        let at = tags.iter().position(|tag| tag == name)?;
        scores.get(at).copied()
    };
    let calm = 1.0 - score("mood_relaxed")?;
    let sum = calm + score("mood_aggressive")? + score("mood_party")?;
    Some((sum * 100.0 / 3.0).round() as i32)
}

/// Write the sound of each song into its row.
pub(super) fn with_sounds(rows: &mut [Value], sounds: &HashMap<Uuid, Sound>) {
    for row in rows {
        let Some(sound) = id(&row["id"]).and_then(|id| sounds.get(&id)) else {
            continue;
        };
        if let Some(tempo) = sound.tempo {
            row["tempo"] = tempo.into();
        }
        if let Some(key) = &sound.key {
            row["key"] = key.as_str().into();
        }
        if let Some(energy) = sound.energy {
            row["energy"] = energy.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_is_short_and_says_no_more_than_allowed() {
        let film = "01a2a722-e5fd-750e-9b52-13fab03ea851";
        let page = json!({"items": [{
            "id": film, "kind": "movie", "title": "A film", "creator": null, "year": 1999,
            "duration_ms": 5_400_400, "genres": ["Drama"], "rating": 7.5,
            "watch_state": "watched", "library_id": film, "artwork": {"poster": "/v1/x"},
        }]});
        let titles = Titles::of(&page);
        let film = Uuid::parse_str(film).unwrap();
        let (rows, found) = titles.rows([film, Uuid::nil()], false);
        assert_eq!(
            found,
            [Found {
                kind: "film",
                id: film
            }]
        );
        assert_eq!(
            rows,
            [
                json!({"id": film, "kind": "film", "title": "A film", "year": 1999,
                "seconds": 5400, "genres": ["Drama"], "rating": 7.5})
            ]
        );
        assert_eq!(titles.rows([film], true).0[0]["watched"], "watched");
    }

    #[test]
    fn energy_needs_all_three_moods() {
        let tags = ["mood_aggressive", "mood_party", "mood_relaxed"].map(String::from);
        assert_eq!(energy(&tags, &[1.0, 1.0, 0.0]), Some(100));
        assert_eq!(energy(&tags, &[0.0, 0.0, 1.0]), Some(0));
        assert_eq!(energy(&tags, &[0.0, 0.0]), None);
        assert_eq!(energy(&[], &[]), None);
    }
}
