//! The voices of the radio host: which ones there are, which one speaks, and
//! which ones the provider refused. A name that Heya does not know can be
//! chosen as well, and is tried.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use super::{Model, Settings, Task, provider};

/// The provider is asked for its own voices once in this time, and a voice that
/// it refused is tried again after it.
const KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// After no answer.
const REST: Duration = Duration::from_secs(10 * 60);
const MOST: usize = 200;
/// Letters of what the provider says about a refusal.
const MOST_WORDS: usize = 300;

/// How a voice sounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "HostVoiceGender")]
pub(in crate::http) enum Gender {
    Feminine,
    Masculine,
}

/// Where the way it speaks is at home.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "HostVoiceAccent")]
pub(in crate::http) enum Accent {
    Argentine,
    Australian,
    Brazilian,
    British,
    Egyptian,
    Filipino,
    Indian,
    Irish,
    Mexican,
    NorthAmerican,
    SouthernUs,
    Spain,
}

use Accent::{
    Argentine, Australian, Brazilian, British, Egyptian, Filipino, Indian, Irish, Mexican,
    NorthAmerican, SouthernUs, Spain,
};
use Gender::{Feminine, Masculine};

/// The name, the language that it was made for (None speaks any), and how it
/// sounds.
type Known = (
    &'static str,
    Option<&'static str>,
    Option<Gender>,
    Option<Accent>,
);

/// The voices of the older speech models. The live ones have them as well.
/// OpenAI does not say how these sound, so this is by ear.
const OLDER: [Known; 10] = [
    ("marin", None, Some(Feminine), None),
    ("cedar", None, Some(Masculine), None),
    ("alloy", None, None, None),
    ("ash", None, Some(Masculine), None),
    ("ballad", None, Some(Masculine), None),
    ("coral", None, Some(Feminine), None),
    ("echo", None, Some(Masculine), None),
    ("sage", None, Some(Feminine), None),
    ("shimmer", None, Some(Feminine), None),
    ("verse", None, Some(Masculine), None),
];

/// The voices that only the live models have, on 27 December 2026:
/// <https://developers.openai.com/api/docs/guides/live-conversations>.
const LIVE: [Known; 38] = [
    ("meridian", Some("en"), Some(Masculine), Some(NorthAmerican)),
    ("halo", Some("en"), Some(Feminine), Some(British)),
    ("stone", Some("en"), Some(Masculine), Some(Irish)),
    ("delta", Some("en"), Some(Feminine), Some(SouthernUs)),
    ("vesper", Some("en"), Some(Masculine), Some(British)),
    ("gleam", Some("en"), Some(Feminine), Some(NorthAmerican)),
    ("willow", Some("en"), Some(Feminine), Some(Irish)),
    ("cinder", Some("en"), Some(Masculine), Some(SouthernUs)),
    ("beacon", Some("en"), Some(Masculine), Some(Filipino)),
    ("pearl", Some("en"), Some(Feminine), Some(Australian)),
    ("quartz", Some("en"), Some(Feminine), Some(Australian)),
    ("ripple", Some("en"), Some(Masculine), Some(Australian)),
    ("aabha", Some("en"), Some(Feminine), Some(Indian)),
    ("nuri", Some("de"), Some(Feminine), None),
    ("juni", Some("de"), Some(Feminine), None),
    ("flitz", Some("de"), Some(Masculine), None),
    ("brise", Some("fr"), Some(Feminine), None),
    ("sillage", Some("fr"), Some(Masculine), None),
    ("senda", Some("es"), Some(Feminine), Some(Spain)),
    ("lino", Some("es"), Some(Masculine), Some(Spain)),
    ("luciernaga", Some("es"), Some(Feminine), Some(Mexican)),
    ("destello", Some("es"), Some(Masculine), Some(Mexican)),
    ("calandria", Some("es"), Some(Feminine), Some(Argentine)),
    ("compas", Some("es"), Some(Masculine), Some(Argentine)),
    ("hornero", Some("es"), Some(Masculine), Some(Argentine)),
    ("bossa", Some("pt"), Some(Feminine), Some(Brazilian)),
    ("tempo", Some("pt"), Some(Masculine), Some(Brazilian)),
    ("yaz", Some("tr"), Some(Feminine), None),
    ("orkun", Some("tr"), Some(Masculine), None),
    ("yomna", Some("ar"), Some(Feminine), Some(Egyptian)),
    ("nader", Some("ar"), Some(Masculine), Some(Egyptian)),
    ("nira", Some("hi"), Some(Feminine), None),
    ("harema", Some("ja"), Some(Feminine), None),
    ("shida", Some("ja"), Some(Masculine), None),
    ("noeul", Some("ko"), Some(Feminine), None),
    ("sandeul", Some("ko"), Some(Masculine), None),
    ("bailin", Some("zh"), Some(Feminine), None),
    ("tanyang", Some("zh"), Some(Masculine), None),
];

/// The voice for a character when nobody chose one. This is the only place
/// where a character has a voice.
pub(in crate::http) fn suggested(character: &str, model: &Model) -> &'static str {
    if !model.live() {
        return "marin";
    }
    match character {
        "cheeky" => "halo",
        "late_night" => "stone",
        "big_energy" => "delta",
        "just_the_facts" => "vesper",
        _ => "meridian",
    }
}

fn known(model: &Model) -> impl Iterator<Item = &'static Known> {
    let live = model.live().then_some(&LIVE);
    live.into_iter().flatten().chain(&OLDER)
}

/// Whether Heya knows that the model has it.
pub(super) fn has(model: &Model, voice: &str) -> bool {
    known(model).any(|(name, ..)| *name == voice)
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[schemars(rename = "HostVoice")]
pub(in crate::http) struct Voice {
    /// What is chosen and sent.
    pub(in crate::http) name: String,
    /// The name for people of one that the provider made for this key.
    pub(in crate::http) title: Option<String>,
    /// The language it was made for, such as `de`. Null for any. It can speak
    /// the others too, with an accent.
    pub(in crate::http) language: Option<&'static str>,
    /// Null when nobody says so, as for an own voice.
    pub(in crate::http) gender: Option<Gender>,
    pub(in crate::http) accent: Option<Accent>,
}

/// Why another voice speaks than the one that was chosen.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[schemars(rename = "HostVoiceProblem")]
pub(in crate::http) struct Problem {
    voice: String,
    /// `not_in_model` or `refused`.
    reason: &'static str,
    /// What the provider said, in its words.
    message: Option<String>,
}

/// A name that can be sent. It goes nowhere else than into its field.
pub(in crate::http) fn sound(name: &str) -> bool {
    (1..=100).contains(&name.chars().count())
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

/// How a request names it. The ID of an own voice goes into an object.
pub(super) fn sent(voice: &str) -> Value {
    if voice.starts_with("voice_") {
        json!({ "id": voice })
    } else {
        voice.into()
    }
}

/// Of which provider, which model and which voice.
type Whose = (Vec<u8>, String, String);

#[derive(Default)]
struct Memory {
    /// The own voices of a key, and when they were asked for.
    own: Option<(Vec<u8>, Instant, Vec<Voice>)>,
    refused: HashMap<Whose, (Instant, String)>,
}

static MEMORY: LazyLock<Mutex<Memory>> = LazyLock::new(Default::default);

fn memory() -> MutexGuard<'static, Memory> {
    MEMORY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn whose(settings: &Settings, model: &str, voice: &str) -> Whose {
    (settings.digest(), model.into(), voice.into())
}

/// The provider does not take this voice.
pub(super) fn refuse(settings: &Settings, model: &str, voice: &str, message: &str) {
    let message = super::facts::line(message);
    let message = message.chars().take(MOST_WORDS).collect();
    let mut memory = memory();
    memory.refused.retain(|_, (at, _)| at.elapsed() < KEPT);
    if memory.refused.len() < MOST {
        let whose = whose(settings, model, voice);
        memory.refused.insert(whose, (Instant::now(), message));
    }
}

/// It spoke.
pub(super) fn accept(settings: &Settings, model: &str, voice: &str) {
    memory().refused.remove(&whose(settings, model, voice));
}

/// What the provider said when it refused the voice.
pub(super) fn refusal(settings: &Settings, model: &str, voice: &str) -> Option<String> {
    let memory = memory();
    let (at, message) = memory.refused.get(&whose(settings, model, voice))?;
    (at.elapsed() < KEPT).then(|| message.clone())
}

fn problem(settings: &Settings, model: &Model, voice: &str) -> Option<Problem> {
    let known_elsewhere = LIVE.iter().any(|(name, ..)| *name == voice);
    let reason = if known_elsewhere && !has(model, voice) {
        ("not_in_model", None)
    } else {
        ("refused", Some(refusal(settings, &model.id, voice)?))
    };
    Some(Problem {
        voice: voice.into(),
        reason: reason.0,
        message: reason.1,
    })
}

/// Which voice speaks for a character.
#[derive(Debug, PartialEq)]
pub(super) struct Choice {
    /// The one that was chosen, also when it cannot speak.
    pub(super) wanted: String,
    /// What can speak, the wanted one first. Never empty.
    pub(super) voices: Vec<String>,
    /// The one for a person who chose none.
    pub(super) usual: String,
    pub(super) problem: Option<Problem>,
}

impl Choice {
    /// The person's own voice comes before the administrator's for the
    /// character, and that before the suggestion.
    pub(super) fn of(settings: &Settings, character: &str, own: Option<&str>) -> Self {
        let model = settings.model(Task::Host);
        let last = suggested(character, &model);
        let speaks = |wanted: &[&str]| -> Vec<String> {
            let mut voices: Vec<String> = Vec::new();
            for voice in wanted {
                if !voices.iter().any(|one| one == voice)
                    && problem(settings, &model, voice).is_none()
                {
                    voices.push((*voice).into());
                }
            }
            if voices.is_empty() {
                voices.push(last.into());
            }
            voices
        };
        let admin = settings.voice(character);
        let usual: Vec<&str> = admin.into_iter().chain([last]).collect();
        let all: Vec<&str> = own.into_iter().chain(usual.iter().copied()).collect();
        Self {
            problem: all
                .first()
                .and_then(|voice| problem(settings, &model, voice)),
            wanted: all.first().copied().unwrap_or(last).into(),
            voices: speaks(&all),
            usual: speaks(&usual).remove(0),
        }
    }
}

/// The voices of the model, with the own ones of the key as far as they were
/// asked for.
pub(super) fn list(settings: &Settings) -> Vec<Voice> {
    let model = settings.model(Task::Host);
    let built_in = known(&model).map(|(name, language, gender, accent)| Voice {
        name: (*name).into(),
        title: None,
        language: *language,
        gender: *gender,
        accent: *accent,
    });
    let own = memory()
        .own
        .as_ref()
        .filter(|(of, _, _)| *of == settings.digest())
        .map(|(_, _, own)| own.clone());
    own.unwrap_or_default()
        .into_iter()
        .chain(built_in)
        .collect()
}

/// The same, after the provider was asked for the own voices of the key. That
/// costs nothing. One without such a list has none.
pub(in crate::http) async fn ask(settings: &Settings, again: bool) -> Vec<Voice> {
    let digest = settings.digest();
    let fresh = memory()
        .own
        .as_ref()
        .is_some_and(|(of, at, _)| *of == digest && at.elapsed() < KEPT);
    if settings.has_key() && (again || !fresh) {
        let found = provider::list(settings, "audio/voices").await;
        let now = Instant::now();
        let (at, own) = match found {
            Some(found) => (now, own(&found)),
            // An older time makes it try again sooner.
            None => (now.checked_sub(KEPT - REST).unwrap_or(now), Vec::new()),
        };
        memory().own = Some((digest, at, own));
    }
    list(settings)
}

fn own(answer: &Value) -> Vec<Voice> {
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|voice| {
            let id = voice["id"].as_str().filter(|id| sound(id))?;
            let title = voice["name"].as_str().map(super::facts::line);
            Some(Voice {
                name: id.into(),
                title: title.filter(|title| !title.is_empty()),
                language: None,
                gender: None,
                accent: None,
            })
        })
        .take(MOST)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(model: &str, voices: &[(&'static str, &str)]) -> Settings {
        Settings {
            on: true,
            // Each test has a memory of its own.
            address: format!("http://{model}.{}", voices.len()),
            month: 1,
            models: vec![(Task::Host, Model::new(model, None).unwrap())],
            off: Vec::new(),
            key: None,
            voices: voices
                .iter()
                .map(|(character, voice)| (*character, (*voice).into()))
                .collect(),
        }
    }

    #[test]
    fn the_person_comes_first_then_the_administrator_then_the_suggestion() {
        let plain = settings("gpt-live-1.2", &[]);
        for (character, voice) in [("easy_going", "meridian"), ("cheeky", "halo")] {
            assert_eq!(Choice::of(&plain, character, None).voices, [voice]);
        }
        let chosen = settings("gpt-live-1.2", &[("cheeky", "gleam")]);
        assert_eq!(
            Choice::of(&chosen, "cheeky", None).voices,
            ["gleam", "halo"]
        );
        let own = Choice::of(&chosen, "cheeky", Some("a new one"));
        assert_eq!(own.voices, ["a new one", "gleam", "halo"]);
        assert_eq!((own.usual.as_str(), own.problem), ("gleam", None));
    }

    #[test]
    fn a_voice_that_cannot_speak_gives_way() {
        let old = settings("gpt-audio-1.5", &[]);
        let gone = Choice::of(&old, "cheeky", Some("halo"));
        assert_eq!(gone.voices, ["marin"]);
        assert_eq!(gone.problem.unwrap().reason, "not_in_model");
        assert_eq!(Choice::of(&old, "cheeky", Some("cedar")).voices[0], "cedar");

        let live = settings("gpt-live-1.2", &[("cheeky", "nobody")]);
        refuse(
            &live,
            "gpt-live-1.2",
            "nobody",
            &format!("No\n{}", "x".repeat(900)),
        );
        let refused = Choice::of(&live, "cheeky", None);
        assert_eq!(
            (refused.voices, refused.usual),
            (vec!["halo".into()], "halo".into())
        );
        let problem = refused.problem.unwrap();
        assert_eq!(
            (problem.reason, problem.voice.as_str()),
            ("refused", "nobody")
        );
        assert_eq!(problem.message.unwrap().chars().count(), MOST_WORDS);
        accept(&live, "gpt-live-1.2", "nobody");
        assert_eq!(Choice::of(&live, "cheeky", None).problem, None);
        // Even a suggestion that was refused is tried, before nobody speaks.
        refuse(&live, "gpt-live-1.2", "stone", "No");
        assert_eq!(Choice::of(&live, "late_night", None).voices, ["stone"]);
    }

    #[test]
    fn the_list_says_how_a_voice_sounds() {
        let list = list(&settings("gpt-live-1.2", &[]));
        let sound = |name: &str| {
            let one = list.iter().find(|voice| voice.name == name).unwrap();
            (one.gender, one.accent)
        };
        assert_eq!(sound("halo"), (Some(Feminine), Some(British)));
        assert_eq!(sound("cedar"), (Some(Masculine), None));
        assert_eq!(sound("alloy"), (None, None));
        assert_eq!(json!(SouthernUs), "southern_us");
    }

    #[test]
    fn every_character_has_a_voice_that_its_model_has() {
        for id in ["gpt-live-1.2", "gpt-audio-1.5"] {
            let model = Model::new(id, None).unwrap();
            for one in &super::super::script::CHARACTERS {
                assert!(has(&model, suggested(one.code, &model)), "{id}");
            }
        }
        assert!(sound("Ny stemme 2") && !sound(" a") && !sound("a\nb") && !sound(""));
        assert_eq!(sent("voice_1"), json!({"id": "voice_1"}));
        let found = own(&json!({"data": [{"id": "voice_1", "name": "Uncle"}, {"id": ""}]}));
        assert_eq!((found.len(), found[0].title.as_deref()), (1, Some("Uncle")));
    }
}
