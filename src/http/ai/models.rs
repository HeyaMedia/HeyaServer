//! Which models the key can use. The provider only gives their names, so Heya
//! says what each one makes and costs, as far as it knows. The list is asked for
//! when an administrator looks at it, and kept for a day.
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;

use super::{
    Known, MICROS_PER_CENT, MODELS, Makes, Model, OPENAI, Question, Settings, Task, Tokens,
    Trouble, ask, ask_whole, known, live, paints, provider, speaks, talks, voices,
};
use crate::Timestamp;

const KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// The least time between two tries.
const APART: Duration = Duration::from_secs(10);
/// No answer is tried again after this.
const REST: Duration = Duration::from_secs(60);
const MOST: usize = 1_000;

/// Other models of OpenAI, with their prices of 27 December 2026. They
/// can be chosen, and Heya does not suggest them.
pub(super) const OLDER: [Known; 25] = [
    known("gpt-6.2-astra", 8_000_000, 400_000, 40_000_000),
    known("gpt-6.1-sol", 2_000_000, 100_000, 10_000_000),
    known("gpt-6-astra", 10_000_000, 1_000_000, 50_000_000),
    known("gpt-6-sol", 2_000_000, 200_000, 10_000_000),
    known("gpt-5.6-sol", 5_000_000, 500_000, 30_000_000),
    known("gpt-5.6-terra", 2_000_000, 200_000, 12_000_000),
    known("gpt-5.6-luna", 200_000, 20_000, 1_200_000),
    known("gpt-5.5", 5_000_000, 500_000, 30_000_000),
    known("gpt-5.5-pro", 30_000_000, 30_000_000, 180_000_000),
    known("gpt-5.4", 2_500_000, 250_000, 15_000_000),
    known("gpt-5.4-pro", 30_000_000, 30_000_000, 180_000_000),
    known("gpt-5.4-mini", 750_000, 75_000, 4_500_000),
    known("gpt-5.4-nano", 200_000, 20_000, 1_250_000),
    known("gpt-5.2", 1_750_000, 175_000, 14_000_000),
    known("gpt-5.2-pro", 21_000_000, 21_000_000, 168_000_000),
    known("gpt-5.1", 1_250_000, 125_000, 10_000_000),
    known("gpt-4o", 2_500_000, 1_250_000, 10_000_000),
    known("gpt-4o-mini", 150_000, 75_000, 600_000),
    known("gpt-4.1", 2_000_000, 500_000, 8_000_000),
    known("gpt-4.1-mini", 400_000, 100_000, 1_600_000),
    paints("gpt-image-2.5-sunburst"),
    paints("gpt-image-2"),
    talks("gpt-live-1.1", 50_000),
    speaks("gpt-audio", 2_500_000, 64_000_000),
    speaks("gpt-audio-mini", 600_000, 20_000_000),
];

/// A model whose prices Heya knows.
pub(super) fn listed(id: &str) -> Option<&'static Known> {
    MODELS.iter().chain(&OLDER).find(|known| known.id == id)
}

/// A model that the provider offers.
#[derive(Clone, Debug, PartialEq)]
struct Offer {
    id: String,
    /// The provider shuts it down on this day.
    ends_on: Option<NaiveDate>,
}

#[derive(Clone)]
struct List {
    /// The address and the key that it is true of.
    of: Vec<u8>,
    at: Timestamp,
    since: Instant,
    offers: Vec<Offer>,
}

#[derive(Default)]
struct Memory {
    list: Option<List>,
    /// The last try that brought nothing.
    failed: Option<(Vec<u8>, Instant, Trouble)>,
}

static MEMORY: LazyLock<Mutex<Memory>> = LazyLock::new(Default::default);

/// What the provider offers, or why that is not known.
pub(in crate::http) struct Offered {
    pub(in crate::http) asked_at: Option<Timestamp>,
    pub(in crate::http) trouble: Option<Trouble>,
    offers: Vec<Offer>,
    /// The provider is OpenAI, whose models Heya knows by itself.
    openai: bool,
}

/// One model for one task.
pub(in crate::http) struct Fit {
    pub(in crate::http) model: String,
    /// Heya knows that it can do the task well. The others may.
    pub(in crate::http) fits: bool,
    pub(in crate::http) mark: Option<&'static str>,
    /// None when nobody told Heya.
    pub(in crate::http) prices: Option<super::Prices>,
    pub(in crate::http) ends_on: Option<NaiveDate>,
    /// About what a try costs.
    pub(in crate::http) try_cents: Option<f64>,
}

impl Offered {
    /// The kept list, or a new one when it is old or `again` is set.
    pub(in crate::http) async fn read(settings: &Settings, again: bool) -> Self {
        let of = settings.digest();
        // Two pages at once ask only once.
        let mut memory = MEMORY.lock().await;
        let kept = memory.list.clone().filter(|list| list.of == of);
        let failed = memory
            .failed
            .as_ref()
            .filter(|(whose, _, _)| *whose == of)
            .map(|(_, at, trouble)| (at.elapsed(), *trouble));
        let fresh = |age: Duration, long: Duration| age < if again { APART } else { long };
        let openai = settings.address == OPENAI;
        let answer = |list: Option<List>, trouble| Self {
            asked_at: list.as_ref().map(|list| list.at),
            trouble,
            offers: list.map(|list| list.offers).unwrap_or_default(),
            openai,
        };
        if settings.key.is_none() && openai {
            return answer(None, Some(Trouble::NoKey));
        }
        if let Some((age, trouble)) = failed
            && fresh(age, REST)
        {
            return answer(kept, Some(trouble));
        }
        if kept
            .as_ref()
            .is_some_and(|list| fresh(list.since.elapsed(), KEPT))
        {
            return answer(kept, None);
        }
        match provider::models(settings).await {
            Ok(found) => {
                let list = List {
                    of,
                    at: Utc::now(),
                    since: Instant::now(),
                    offers: offers(&found),
                };
                memory.list = Some(list.clone());
                memory.failed = None;
                answer(Some(list), None)
            }
            Err(trouble) => {
                memory.failed = Some((of, Instant::now(), trouble));
                answer(kept, Some(trouble))
            }
        }
    }

    /// Whether the provider named any model.
    pub(in crate::http) fn listed(&self) -> bool {
        !self.offers.is_empty()
    }

    pub(in crate::http) fn gone(&self, model: &str) -> bool {
        self.listed() && !self.offers.iter().any(|offer| offer.id == model)
    }

    pub(in crate::http) fn ends_on(&self, model: &str) -> Option<NaiveDate> {
        self.offers.iter().find(|offer| offer.id == model)?.ends_on
    }

    /// What can be chosen for the task, the best known first.
    pub(in crate::http) fn fits(&self, task: Task) -> Vec<Fit> {
        self.fits_on(task, Utc::now().date_naive())
    }

    fn fits_on(&self, task: Task, today: NaiveDate) -> Vec<Fit> {
        let own: Vec<Offer>;
        let offers = if self.offers.is_empty() && self.openai {
            own = MODELS
                .iter()
                .map(|known| Offer {
                    id: known.id.into(),
                    ends_on: None,
                })
                .collect();
            &own
        } else {
            &self.offers
        };
        let place = |id: &str| MODELS.iter().position(|known| known.id == id);
        let copy = |id: &str| {
            whole_name(id).is_some_and(|name| offers.iter().any(|offer| offer.id == name))
        };
        let mut fits: Vec<Fit> = offers
            .iter()
            .filter(|offer| {
                offer.ends_on.is_none_or(|day| day > today)
                    && makes(&offer.id) == Some(task.needs())
                    && !copy(&offer.id)
            })
            .map(|offer| {
                let model = listed(&offer.id).map(Known::model);
                Fit {
                    fits: place(&offer.id).is_some(),
                    mark: None,
                    try_cents: model.as_ref().map(|model| cents(model.cost(a_try(task)))),
                    prices: model.map(|model| model.prices),
                    ends_on: offer.ends_on,
                    model: offer.id.clone(),
                }
            })
            .collect();
        fits.sort_by(|a, b| {
            let of = |fit: &Fit| place(&fit.model).unwrap_or(MODELS.len());
            of(a).cmp(&of(b)).then_with(|| {
                let price = |fit: &Fit| fit.prices.is_none();
                price(a).cmp(&price(b)).then_with(|| b.model.cmp(&a.model))
            })
        });
        mark(&mut fits, task);
        fits
    }
}

/// One word for each of the known models that has something to say for it.
fn mark(fits: &mut [Fit], task: Task) {
    let usual = task.default_model().id;
    let best = match task.needs() {
        Makes::Text => Some("gpt-6.3-astra"),
        Makes::Pictures => Some("gpt-image-2.6-sunburst"),
        Makes::Speech => None,
    };
    let price = |fit: &Fit| fit.prices.map(|prices| prices.output);
    let known = |fit: &&Fit| fit.fits && fit.ends_on.is_none();
    let lowest = fits.iter().filter(known).filter_map(price).min();
    // Of several with one price none is the cheapest.
    let alone = fits
        .iter()
        .filter(known)
        .filter(|fit| price(fit) == lowest)
        .count()
        == 1
        && fits.iter().filter(known).count() > 1;
    for fit in fits {
        if !known(&&*fit) {
            continue;
        }
        fit.mark = if fit.model == usual {
            Some("recommended")
        } else if best == Some(&fit.model) {
            Some("best")
        } else if alone && price(fit) == lowest {
            Some("cheapest")
        } else {
            None
        };
    }
}

/// The names out of the provider's answer.
fn offers(answer: &Value) -> Vec<Offer> {
    let mut offers: Vec<Offer> = answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            Some(Offer {
                id: model["id"].as_str().filter(|id| super::named(id))?.into(),
                ends_on: model["shutdown_date"]
                    .as_str()
                    .and_then(|day| day.get(..10)?.parse().ok()),
            })
        })
        .take(MOST)
        .collect();
    offers.sort_by(|a, b| a.id.cmp(&b.id));
    offers.dedup_by(|a, b| a.id == b.id);
    offers
}

/// What a model makes, by its name when Heya does not know it. None for one that
/// surely cannot do any of the tasks.
fn makes(id: &str) -> Option<Makes> {
    if let Some(known) = listed(id) {
        return Some(known.makes);
    }
    let id = id.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| id.contains(part));
    if has(&[
        "embed",
        "rerank",
        "moderation",
        "whisper",
        "transcribe",
        "tts",
        "realtime",
        "live-transcribe",
        "live-translate",
        "search-api",
        "sora",
        // Only for those who have a contract for it.
        "-healthcare",
    ]) {
        return None;
    }
    Some(
        if has(&[
            "gpt-image",
            "dall-e",
            "imagen",
            "flux",
            "stable-diffusion",
            "sdxl",
        ]) {
            Makes::Pictures
        } else if has(&["gpt-audio", "audio-preview", "gpt-live"]) {
            Makes::Speech
        } else {
            Makes::Text
        },
    )
}

/// The name without the day of a fixed copy, such as `gpt-5.5-2026-04-23`.
fn whole_name(id: &str) -> Option<&str> {
    let (name, day) = id.split_at_checked(id.len().checked_sub(11)?)?;
    day.strip_prefix('-')?.parse::<NaiveDate>().ok()?;
    Some(name)
}

fn cents(micros: i64) -> f64 {
    micros as f64 / MICROS_PER_CENT as f64
}

/// About what a try uses.
fn a_try(task: Task) -> Tokens {
    let (input, output) = match task.needs() {
        Makes::Text => (150, 60),
        Makes::Pictures => (20, 300),
        Makes::Speech => (60, 80),
    };
    Tokens {
        input,
        output,
        ms: 5_000,
        ..Tokens::default()
    }
}

/// How a try went: why it did not work, and what it cost in cents when that is
/// known.
pub(in crate::http) struct Tried {
    pub(in crate::http) result: &'static str,
    pub(in crate::http) cents: Option<f64>,
}

/// Ask the model of a task for something small of the kind that the task needs.
pub(in crate::http) async fn attempt(pool: &PgPool, settings: &Settings, task: Task) -> Tried {
    let model = settings.model(task);
    let asked = match (task.needs(), task) {
        (Makes::Text, Task::Assistant) => with_a_tool(pool, settings).await,
        (Makes::Text, _) => with_a_shape(pool, settings, task).await,
        (Makes::Pictures, _) => a_picture(pool, settings, task, &model).await,
        (Makes::Speech, _) => a_word(pool, settings, task, &model).await,
    };
    match asked {
        Ok((result, micros)) => Tried {
            result,
            cents: micros.map(cents),
        },
        Err(trouble) => Tried {
            result: trouble.code(),
            cents: None,
        },
    }
}

type Asked = Result<(&'static str, Option<i64>), Trouble>;
const READY: &str = "ready";

/// The assistant is of no use without the tools of Heya.
async fn with_a_tool(pool: &PgPool, settings: &Settings) -> Asked {
    let tool = json!({"type": "function", "name": "count_songs", "strict": true,
        "description": "Say how many songs the library has.",
        "parameters": {"type": "object", "properties": {}, "required": [],
            "additionalProperties": false}});
    let question = Question {
        task: Task::Assistant,
        instructions: "You help with a music library. Use the tool to look things up.",
        input: &[json!({"role": "user", "content": "How many songs do I have?"})],
        tools: &[tool],
        shape: None,
        most: 500,
    };
    let reply = ask(pool, settings, question, |_: &str| {}).await?;
    let called = reply
        .items
        .iter()
        .any(|item| item["type"] == "function_call");
    Ok((if called { READY } else { "no_tools" }, reply.micros))
}

async fn with_a_shape(pool: &PgPool, settings: &Settings, task: Task) -> Asked {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(rename = "heard")]
        _heard: bool,
    }
    let shape = json!({"type": "object", "properties": {"heard": {"type": "boolean"}},
        "required": ["heard"], "additionalProperties": false});
    let question = Question {
        task,
        instructions: "Answer with JSON.",
        input: &[json!({"role": "user", "content": "Do you hear me?"})],
        tools: &[],
        shape: Some(&shape),
        most: 500,
    };
    let mut answer = String::new();
    let reply = ask(pool, settings, question, |text: &str| answer.push_str(text)).await?;
    serde_json::from_str::<Answer>(&answer).map_err(|_| Trouble::Failed)?;
    Ok((READY, reply.micros))
}

async fn a_picture(pool: &PgPool, settings: &Settings, task: Task, model: &Model) -> Asked {
    let body = json!({"prompt": "A plain blue circle on white.", "n": 1, "size": "1024x1024",
        "quality": "low", "output_format": "webp"});
    let answer = ask_whole(pool, settings, task, "images/generations", body, 1_800).await?;
    if answer["data"][0]["b64_json"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        return Err(Trouble::Failed);
    }
    Ok((READY, provider::cost(model, &answer)))
}

async fn a_word(pool: &PgPool, settings: &Settings, task: Task, model: &Model) -> Asked {
    // One that every model of its kind has.
    let voice = voices::suggested("", model);
    if model.live() {
        let part = live::Part {
            voice,
            instructions: "You are a voice actor. Say the script and nothing else.",
            script: "Hello.",
        };
        let whole = |heard: &str| !heard.is_empty();
        let (_, micros) = live::perform(pool, settings, part, whole).await?;
        return Ok((READY, Some(micros)));
    }
    let body = json!({"modalities": ["text", "audio"],
        "audio": {"voice": voice, "format": "mp3"},
        "max_completion_tokens": 300, "store": false,
        "messages": [{"role": "user", "content": "Say only: Hello."}]});
    let answer = ask_whole(pool, settings, task, "chat/completions", body, 300).await?;
    let sound = &answer["choices"][0]["message"]["audio"]["data"];
    if sound.as_str().is_none_or(str::is_empty) {
        return Err(Trouble::Failed);
    }
    Ok((READY, provider::cost(model, &answer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(names: &[(&str, Option<&str>)]) -> Offered {
        let data: Vec<Value> = names
            .iter()
            .map(|(id, end)| json!({"id": id, "shutdown_date": end}))
            .collect();
        Offered {
            asked_at: None,
            trouble: None,
            offers: offers(&json!({ "data": data })),
            openai: true,
        }
    }

    fn names(fits: &[Fit]) -> Vec<(&str, bool, Option<&str>)> {
        fits.iter()
            .map(|fit| (fit.model.as_str(), fit.fits, fit.mark))
            .collect()
    }

    #[test]
    fn a_task_gets_the_models_that_can_do_it() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        let offered = offered(&[
            ("gpt-6-luna", None),
            ("gpt-6.2-sol", None),
            ("gpt-6.3-astra", None),
            ("gpt-5.5", None),
            ("gpt-5.5-2026-04-23", None),
            ("gpt-9-2027-01-01", None),
            ("gpt-4o", Some("2027-01-14")),
            ("gpt-5.1", Some("2026-12-01")),
            ("text-embedding-3-small", None),
            ("omni-moderation-latest", None),
            ("gpt-4o-transcribe", None),
            ("gpt-realtime-2.1", None),
            ("gpt-image-2.5-flare", None),
            ("gpt-image-2.6-sunburst", None),
            ("gpt-audio-1.5", None),
            ("gpt-live-1.2", None),
            ("gpt-live-1.3", None),
            ("gpt-live-transcribe", None),
            ("gpt-audio", Some("2027-01-20")),
            ("no name", None),
        ]);
        let text = offered.fits_on(Task::Assistant, day);
        assert_eq!(
            names(&text),
            [
                ("gpt-6.3-astra", true, Some("best")),
                ("gpt-6.2-sol", true, Some("recommended")),
                ("gpt-6-luna", true, Some("cheapest")),
                ("gpt-5.5", false, None),
                ("gpt-4o", false, None),
                ("gpt-9-2027-01-01", false, None),
            ]
        );
        assert!(text[3].prices.is_some() && text[4].ends_on.is_some());
        assert!(text[5].prices.is_none() && text[5].try_cents.is_none());
        assert_eq!(
            names(&offered.fits_on(Task::Covers, day)),
            [
                ("gpt-image-2.5-flare", true, Some("recommended")),
                ("gpt-image-2.6-sunburst", true, Some("best")),
            ]
        );
        assert_eq!(
            names(&offered.fits_on(Task::Host, day)),
            [
                ("gpt-live-1.2", true, Some("recommended")),
                ("gpt-audio-1.5", true, None),
                ("gpt-audio", false, None),
                ("gpt-live-1.3", false, None),
            ]
        );
        assert!(offered.gone("gpt-6.1-terra") && !offered.gone("gpt-5.5-2026-04-23"));
    }

    #[test]
    fn without_a_list_only_openai_has_known_models() {
        let mut none = offered(&[]);
        assert_eq!(none.fits(Task::Assistant).len(), 4);
        assert!(!none.gone("gpt-6.2-sol"));
        none.openai = false;
        assert!(none.fits(Task::Assistant).is_empty());
    }

    #[test]
    fn a_model_of_a_program_at_home_is_offered_without_a_price() {
        let mut home = offered(&[("llama4:70b", None), ("nomic-embed-text:latest", None)]);
        home.openai = false;
        let fits = home.fits(Task::Recap);
        assert_eq!(names(&fits), [("llama4:70b", false, None)]);
        assert!(fits[0].prices.is_none());
    }
}
