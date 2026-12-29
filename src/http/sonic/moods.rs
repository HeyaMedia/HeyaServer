//! Songs for a mood. A mood is a sound, so its name alone says too little to the
//! model that compares texts with songs: `angry` lies near to people who talk.
//! Here each mood has descriptions of its music, and speech is taken away from
//! them. The scores that the analysis gave each song then have a say too.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use rand_core::{OsRng, RngCore};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ApiError, search};
use crate::sonic::text;

/// A verse and a chorus of 16 bars each last about a minute at 120 beats a
/// minute. What is shorter is an intro, a skit or an interlude.
const SONG_MS: i64 = 60_000;
/// Songs near to the descriptions, before the scores of the analysis count.
pub(super) const NEAR: i64 = 2000;
/// So many songs a queue gets, where there are enough.
pub(super) const SONGS: usize = 100;
/// Of so many the queue is chosen.
const BEST: usize = 800;
/// How far chance may move a song, as a part of the whole order. It brings
/// other songs next time, and none that does not fit.
const CHANCE: f32 = 0.15;

pub(super) struct Mood {
    pub(super) name: &'static str,
    says: [&'static str; 3],
    /// Scores of the analysis that speak for it, or against it.
    scores: &'static [(&'static str, f32)],
}

/// The moods that heya.media names, see its `catalog/more/moods.rs`.
const MOODS: [Mood; 11] = [
    Mood {
        name: "Happy",
        says: [
            "happy, cheerful pop song with a catchy chorus",
            "joyful upbeat song with singing and hand claps",
            "sunny feel-good soul and funk music to dance to",
        ],
        scores: &[("mood_happy", 1.0), ("mood_sad", -0.5)],
    },
    Mood {
        name: "Energetic",
        says: [
            "energetic, fast song with a driving beat and singing",
            "high energy dance music with a fast rhythm",
            "lively rock song with fast guitars and drums",
        ],
        scores: &[
            ("mood_party", 1.0),
            ("mood_relaxed", -1.0),
            ("mood_sad", -0.5),
        ],
    },
    Mood {
        name: "Angry",
        says: [
            "angry, aggressive music with loud guitars and shouting",
            "furious heavy music with distorted guitars and hard drums",
            "hostile, raging song with screamed vocals",
        ],
        scores: &[("mood_aggressive", 1.0), ("mood_relaxed", -0.5)],
    },
    Mood {
        name: "Intense",
        says: [
            "intense, powerful music full of tension",
            "gritty passionate song that builds up to a loud climax",
            "tense dramatic music with heavy drums",
        ],
        scores: &[("mood_aggressive", 0.5), ("mood_relaxed", -1.0)],
    },
    Mood {
        name: "Epic",
        says: [
            "epic orchestral music with choir and big drums",
            "triumphant cinematic music with brass and strings",
            "grand, theatrical anthem that builds up",
        ],
        scores: &[("mood_relaxed", -0.5), ("mood_party", -0.5)],
    },
    Mood {
        name: "Dreamy",
        says: [
            "dreamy, ethereal music with soft synthesizers and reverb",
            "hazy dream pop with floating guitars",
            "hypnotic atmospheric music with a floating sound",
        ],
        scores: &[
            ("mood_relaxed", 0.6),
            ("mood_party", -0.6),
            ("mood_aggressive", -0.5),
        ],
    },
    Mood {
        name: "Relaxed",
        says: [
            "relaxed, mellow music with a slow groove",
            "calm peaceful music with soft guitar",
            "smooth laid back music to unwind",
        ],
        scores: &[("mood_relaxed", 1.0), ("mood_aggressive", -0.5)],
    },
    Mood {
        name: "Reflective",
        says: [
            "reflective, thoughtful music with soft piano",
            "nostalgic, quiet song with acoustic guitar",
            "introspective slow song with gentle singing",
        ],
        scores: &[("mood_acoustic", 0.5), ("mood_party", -1.0)],
    },
    Mood {
        name: "Dark",
        says: [
            "dark, gloomy music in a minor key",
            "ominous, eerie music with deep bass",
            "moody sinister music with cold synthesizers",
        ],
        scores: &[("mood_happy", -1.0)],
    },
    Mood {
        name: "Sad",
        says: [
            "sad, melancholic music with a slow piano",
            "sorrowful ballad with a mournful voice",
            "heartbroken slow song in a minor key",
        ],
        scores: &[
            ("mood_sad", 1.0),
            ("mood_happy", -0.5),
            ("mood_party", -0.5),
        ],
    },
    Mood {
        name: "Romantic",
        says: [
            "romantic, tender love song",
            "sensual slow music with a warm voice",
            "intimate love ballad with strings",
        ],
        scores: &[("mood_aggressive", -1.0), ("mood_party", -0.5)],
    },
];

/// What is near to a mood in words, and is no music.
const SPEECH: [&str; 4] = [
    "a person talking",
    "a comedy skit with people talking",
    "spoken word without music",
    "an interview on the radio",
];

/// The mood that a text names, and nothing besides.
pub(super) fn named(text: &str) -> Option<&'static Mood> {
    let text = text.trim();
    MOODS
        .iter()
        .find(|mood| mood.name.eq_ignore_ascii_case(text))
}

/// The scores of the analysis that a mood can ask for.
pub(super) const SCORES: [&str; 6] = [
    "mood_happy",
    "mood_sad",
    "mood_aggressive",
    "mood_relaxed",
    "mood_party",
    "mood_acoustic",
];

async fn middle(texts: &[&str]) -> Option<Vec<f32>> {
    let mut sum = Vec::new();
    for text in texts {
        let said = text::embed(text).await?;
        sum.resize(said.vector().len(), 0.);
        for (sum, part) in sum.iter_mut().zip(said.vector()) {
            *sum += part;
        }
    }
    search::normalize(sum)
}

impl Mood {
    /// Where its music lies. None without the model.
    pub(super) async fn sound(&self) -> Option<text::Query> {
        static KNOWN: LazyLock<Mutex<HashMap<&'static str, Vec<f32>>>> =
            LazyLock::new(Default::default);
        let kept = KNOWN.lock().unwrap().get(self.name).cloned();
        if let Some(vector) = kept {
            return Some(text::Query::of(vector));
        }
        let (mood, speech) = (middle(&self.says).await?, middle(&SPEECH).await?);
        let away = mood.iter().zip(&speech).map(|(m, s)| m - s / 2.);
        let vector = search::normalize(away.collect())?;
        KNOWN.lock().unwrap().insert(self.name, vector.clone());
        Some(text::Query::of(vector))
    }

    /// What the analysis says of the song, above 0 when it agrees.
    fn agrees(&self, scores: &[Option<f32>]) -> f32 {
        self.scores
            .iter()
            .filter_map(|(name, weight)| {
                let place = SCORES.iter().position(|known| known == name)?;
                Some(weight * (scores.get(place).copied()??.clamp(0., 1.) * 2. - 1.))
            })
            .sum()
    }
}

#[derive(sqlx::FromRow)]
struct Heard {
    id: Uuid,
    style: Option<String>,
    duration_ms: Option<i64>,
    /// Its genre, or that of its album, says so.
    christmas: bool,
    scores: Vec<Option<f32>>,
}

/// The songs near to a mood in a new order, each with a number from 0 to 1.
/// Speech and what is too short for a song are left out, and Christmas music
/// outside December.
pub(super) async fn order(
    conn: &mut PgConnection,
    mood: &Mood,
    near: &[(Uuid, f32)],
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    let ids: Vec<Uuid> = near.iter().map(|song| song.0).collect();
    let heard: Vec<Heard> = sqlx::query_as(
        "SELECT DISTINCT ON (s.entity_id) s.entity_id AS id,p.styles[1] AS style,
             f.duration_ms::bigint AS duration_ms,
             EXISTS(SELECT FROM entities t JOIN entity_fields d ON d.field_type='detail' AND d.entity_id IN (t.id,t.parent_id)
                 WHERE t.id=s.entity_id AND d.key='genre'
                   AND d.value ~* '(christmas|xmas|^holiday)') AS christmas,
             ARRAY(SELECT p.tag_scores[array_position(p.tags,name)]
                   FROM unnest($2::text[]) WITH ORDINALITY t(name,n) ORDER BY n) AS scores
         FROM entity_files s JOIN library_files f ON f.id=s.file_id
         JOIN sonic_analysis p ON p.file_id=s.file_id
         WHERE s.entity_id=ANY($1) ORDER BY s.entity_id,p.file_id",
    )
    .bind(&ids)
    .bind(SCORES.as_slice())
    .fetch_all(conn)
    .await?;
    let near: HashMap<Uuid, f32> = near.iter().copied().collect();
    let december = chrono::Datelike::month(&chrono::Utc::now()) == 12;
    let heard = heard.into_iter().filter(|song| december || !song.christmas);
    Ok(ranked(mood, &near, heard.collect(), |_| {
        OsRng.next_u32() as f32 / u32::MAX as f32 * CHANCE
    }))
}

fn ranked(
    mood: &Mood,
    near: &HashMap<Uuid, f32>,
    mut heard: Vec<Heard>,
    chance: impl Fn(Uuid) -> f32,
) -> Vec<(Uuid, f32)> {
    heard.retain(|song| {
        let speech = song.style.as_deref();
        !speech.is_some_and(|style| style.starts_with("Non-Music"))
            && song.duration_ms.is_some_and(|long| long >= SONG_MS)
    });
    // How far a song stands out among these, as the numbers of two texts
    // cannot be compared.
    let count = heard.len().max(1) as f32;
    let middle = heard.iter().map(|song| near[&song.id]).sum::<f32>() / count;
    let spread = heard
        .iter()
        .map(|song| (near[&song.id] - middle).powi(2))
        .sum::<f32>();
    let spread = (spread / count).sqrt().max(f32::EPSILON);
    let mut songs: Vec<(Uuid, f32)> = heard
        .iter()
        .map(|song| {
            let near = (near[&song.id] - middle) / spread;
            (song.id, near + mood.agrees(&song.scores))
        })
        .collect();
    // Later ones would not get a place among the wanted songs.
    songs.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let last = songs.len().max(1) as f32;
    for (place, song) in songs.iter_mut().enumerate() {
        song.1 = 1. - place as f32 / last - chance(song.0);
    }
    songs.truncate(BEST);
    songs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(n: u128, style: &str, minutes: f32, happy: f32) -> Heard {
        Heard {
            id: Uuid::from_u128(n),
            style: Some(style.into()),
            duration_ms: Some((minutes * 60_000.) as i64),
            christmas: false,
            scores: vec![Some(happy), None, None, None, None, None],
        }
    }

    #[test]
    fn speech_and_skits_are_no_songs_and_the_analysis_has_a_say() {
        let heard = vec![
            song(1, "Non-Music---Comedy", 3., 1.),
            song(2, "Pop---Ballad", 0.5, 1.),
            song(3, "Pop---Ballad", 3., 0.1),
            song(4, "Pop---Europop", 3., 0.9),
        ];
        let near = (1..=4).map(|n| (Uuid::from_u128(n), 0.3)).collect();
        let mood = named(" happy ").unwrap();
        let songs: Vec<_> = ranked(mood, &near, heard, |_| 0.)
            .iter()
            .map(|song| song.0.as_u128())
            .collect();
        assert_eq!(songs, [4, 3]);
        assert!(named("happy songs from the coast").is_none());
    }

    #[test]
    fn every_mood_asks_only_for_scores_that_there_are() {
        for mood in &MOODS {
            assert!(mood.scores.iter().all(|(name, _)| SCORES.contains(name)));
        }
    }
}
