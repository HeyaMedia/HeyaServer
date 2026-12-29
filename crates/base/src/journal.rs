//! The last server log lines, kept in memory for administrators. A restart
//! clears them. The process log on stderr remains the full record.
//!
//! What is kept here can be read over the network, so secrets are taken out as
//! a line is stored, and lines for the terminal only are left out.
use std::{
    collections::VecDeque,
    fmt::{Debug, Write},
    sync::{LazyLock, Mutex, OnceLock},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing_subscriber::{EnvFilter, Layer, Registry, layer::Context, reload};

const KEPT: usize = 10_000;
/// Lines with this target are written to the process log only.
pub const TERMINAL_ONLY: &str = "heya::terminal_only";
const LONGEST: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Serialize, JsonSchema)]
pub struct Line {
    /// Rises by one for each line since this process started.
    pub sequence: u64,
    pub at: crate::Timestamp,
    pub level: Severity,
    /// The module that wrote the line.
    pub source: String,
    /// The part of the server, such as `library` or `metadata`.
    pub part: String,
    pub message: String,
    /// Structured values as `name=value`, separated by spaces.
    pub details: String,
}

#[derive(Default)]
struct Ring {
    next: u64,
    lines: VecDeque<Line>,
}

static RING: LazyLock<Mutex<Ring>> = LazyLock::new(Mutex::default);

fn ring() -> std::sync::MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct Journal;

#[derive(Default)]
struct Text {
    message: String,
    details: String,
}

/// The part of Heya that a module belongs to, or the library that logged.
fn part(source: &str) -> &str {
    let mut names = source.split("::");
    let first = names.next().unwrap_or_default();
    match first {
        "heya" => names.next().unwrap_or(first),
        _ => first,
    }
}

/// Names whose values are never kept.
const SECRETS: [&str; 9] = [
    "token",
    "password",
    "secret",
    "authorization",
    "cookie",
    "api_key",
    "apikey",
    "api_sig",
    "signature",
];

/// Takes out what could be used to sign in: sign-in data in an address, the
/// values of its query, named secrets, bearer tokens and long random words.
fn scrub(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut bearer = false;
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        let gap = &piece[word.len()..];
        if bearer && !word.is_empty() {
            clean.push_str("***");
        } else {
            clean.push_str(&scrub_word(word));
        }
        bearer = word.eq_ignore_ascii_case("bearer") || word.ends_with("=Bearer");
        clean.push_str(gap);
    }
    clean
}

fn scrub_word(word: &str) -> String {
    let mut word = word.to_owned();
    // `scheme://name:password@host`
    if let Some(start) = word.find("://").map(|at| at + 3) {
        let end = word[start..].find('/').map_or(word.len(), |at| start + at);
        if let Some(at) = word[start..end].rfind('@') {
            word.replace_range(start..start + at, "***");
        }
    }
    // Every value of a query.
    if let Some(start) = word.find('?').filter(|&at| word[at..].contains('=')) {
        let query = word[start + 1..]
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((name, value)) => {
                    let closing = value.len() - value.trim_end_matches([')', '"', '\'', ',']).len();
                    format!("{name}=***{}", &value[value.len() - closing..])
                }
                None => pair.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("&");
        word.replace_range(start + 1.., &query);
    }
    if let Some((name, value)) = word.split_once(['=', ':'])
        && !value.is_empty()
        && SECRETS.iter().any(|secret| {
            name.trim_matches(['"', '\''])
                .to_ascii_lowercase()
                .ends_with(secret)
        })
    {
        return format!("{name}=***");
    }
    hide_random(&word)
}

/// A run of 32 or more letters and digits that is no identifier of an item.
fn hide_random(word: &str) -> String {
    let inside = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut clean = String::with_capacity(word.len());
    for run in word.split_inclusive(|c| !inside(c)) {
        let body = run.trim_end_matches(|c| !inside(c));
        let random = body.len() >= 32
            // Identifiers of items are written with their dashes.
            && !(body.len() == 36 && uuid::Uuid::try_parse(body).is_ok())
            && body.bytes().any(|b| b.is_ascii_digit())
            && body.bytes().any(|b| b.is_ascii_alphabetic());
        clean.push_str(if random { "***" } else { body });
        clean.push_str(&run[body.len()..]);
    }
    clean
}

fn clip(text: &mut String) {
    if text.len() > LONGEST {
        let end = (0..=LONGEST).rev().find(|&i| text.is_char_boundary(i));
        text.truncate(end.unwrap_or(0));
        text.push('…');
    }
}

impl Visit for Text {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_debug(field, &format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let gap = if self.details.is_empty() { "" } else { " " };
            let _ = write!(self.details, "{gap}{}={value:?}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Journal {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == TERMINAL_ONLY {
            return;
        }
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => Severity::Error,
            tracing::Level::WARN => Severity::Warn,
            tracing::Level::INFO => Severity::Info,
            _ => Severity::Debug,
        };
        let mut text = Text::default();
        event.record(&mut text);
        text.message = scrub(&text.message);
        text.details = scrub(&text.details);
        clip(&mut text.message);
        clip(&mut text.details);
        let mut ring = ring();
        ring.next += 1;
        let sequence = ring.next;
        if ring.lines.len() == KEPT {
            ring.lines.pop_front();
        }
        ring.lines.push_back(Line {
            sequence,
            at: chrono::Utc::now(),
            level,
            source: event.metadata().target().to_owned(),
            part: part(event.metadata().target()).to_owned(),
            message: text.message,
            details: text.details,
        });
    }
}

/// How much Heya's own modules log.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(rename = "LogVerbosity")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

static FILTER: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();
/// The level that an administrator chose for this process.
static CHOSEN: Mutex<Option<Level>> = Mutex::new(None);

/// The configured filter, with Heya's own level replaced when one is given.
/// Libraries keep their configured levels.
fn directives(own: Option<Level>) -> anyhow::Result<EnvFilter> {
    let mut filter = EnvFilter::builder()
        .with_default_directive(tracing::Level::INFO.into())
        .from_env()?
        .add_directive("ort=error".parse()?)
        // The tag reader warns about every odd frame of a file it can read.
        .add_directive("lofty=error".parse()?);
    if let Some(level) = own {
        filter = filter.add_directive(format!("heya={}", level.name()).parse()?);
    }
    Ok(filter)
}

/// The process log filter. It can change while the server runs.
pub fn filter() -> anyhow::Result<reload::Layer<EnvFilter, Registry>> {
    let (layer, handle) = reload::Layer::new(directives(None)?);
    let _ = FILTER.set(handle);
    Ok(layer)
}

/// Choose Heya's level until the process stops. `None` returns to the
/// configured level.
pub fn set_level(level: Option<Level>) -> anyhow::Result<()> {
    let mut chosen = CHOSEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(handle) = FILTER.get() {
        handle.reload(directives(level)?)?;
    }
    *chosen = level;
    Ok(())
}

/// The level in effect for Heya (`None` when logging is off) and whether an
/// administrator chose it.
pub fn level() -> (Option<Level>, bool) {
    let chosen = *CHOSEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let effective = if tracing::enabled!(target: "heya", tracing::Level::TRACE) {
        Some(Level::Trace)
    } else if tracing::enabled!(target: "heya", tracing::Level::DEBUG) {
        Some(Level::Debug)
    } else if tracing::enabled!(target: "heya", tracing::Level::INFO) {
        Some(Level::Info)
    } else if tracing::enabled!(target: "heya", tracing::Level::WARN) {
        Some(Level::Warn)
    } else if tracing::enabled!(target: "heya", tracing::Level::ERROR) {
        Some(Level::Error)
    } else {
        None
    };
    (effective, chosen.is_some())
}

/// Which lines are wanted.
pub struct Wanted {
    pub least: Severity,
    pub part: Option<String>,
    /// Text in the message, the details or the source.
    pub text: Option<String>,
}

impl Wanted {
    fn matches(&self, line: &Line, lower: Option<&str>) -> bool {
        line.level >= self.least
            && self.part.as_ref().is_none_or(|part| line.part == *part)
            && lower.is_none_or(|wanted| {
                [&line.message, &line.details, &line.source]
                    .iter()
                    .any(|text| text.to_lowercase().contains(wanted))
            })
    }

    fn lower(&self) -> Option<String> {
        self.text
            .as_deref()
            .map(str::to_lowercase)
            .filter(|text| !text.is_empty())
    }
}

/// Matching lines, newest first.
pub fn read(
    wanted: &Wanted,
    until: Option<crate::Timestamp>,
    before: Option<u64>,
    after: Option<u64>,
    limit: usize,
) -> Vec<Line> {
    let lower = wanted.lower();
    ring()
        .lines
        .iter()
        .rev()
        .take_while(|line| after.is_none_or(|after| line.sequence > after))
        .filter(|line| before.is_none_or(|before| line.sequence < before))
        .filter(|line| until.is_none_or(|until| line.at <= until))
        .filter(|line| wanted.matches(line, lower.as_deref()))
        .take(limit)
        .cloned()
        .collect()
}

#[derive(Serialize, JsonSchema)]
pub struct Bucket {
    /// The start of the bucket.
    pub at: crate::Timestamp,
    pub debug: u32,
    pub info: u32,
    pub warn: u32,
    pub error: u32,
}

#[derive(Serialize, JsonSchema)]
pub struct Part {
    pub name: String,
    pub lines: u32,
}

/// One message however often it was written.
#[derive(Serialize, JsonSchema)]
pub struct Repeated {
    pub level: Severity,
    pub part: String,
    pub message: String,
    pub count: u32,
    pub last_at: crate::Timestamp,
    /// The details of the last one.
    pub details: String,
}

#[derive(Serialize, JsonSchema)]
pub struct Summary {
    /// The time that each bucket covers.
    pub step_seconds: i64,
    /// At most 60, oldest first. A time without lines has no bucket.
    pub buckets: Vec<Bucket>,
    /// Every part that wrote a line, whatever is filtered.
    pub parts: Vec<Part>,
    /// The 100 written most often among the matching lines.
    pub repeated: Vec<Repeated>,
}

/// Counts of the matching lines that are still kept.
pub fn summary(wanted: &Wanted) -> Summary {
    let lower = wanted.lower();
    let ring = ring();
    let first = ring.lines.front().map(|line| line.at.timestamp());
    let last = ring.lines.back().map(|line| line.at.timestamp());
    let span = last.zip(first).map_or(0, |(last, first)| last - first);
    // Whole minutes, so that the bucket edges stay when lines come and go.
    let step = (span / 59 / 60 + 1) * 60;
    let mut buckets = std::collections::BTreeMap::<i64, Bucket>::new();
    let mut parts = std::collections::BTreeMap::<&str, u32>::new();
    let mut repeated = std::collections::HashMap::<(Severity, &str, &str), Repeated>::new();
    for line in &ring.lines {
        *parts.entry(&line.part).or_default() += 1;
        if !wanted.matches(line, lower.as_deref()) {
            continue;
        }
        let from = line.at.timestamp().div_euclid(step) * step;
        let bucket = buckets.entry(from).or_insert_with(|| Bucket {
            at: chrono::DateTime::from_timestamp(from, 0).unwrap_or(line.at),
            debug: 0,
            info: 0,
            warn: 0,
            error: 0,
        });
        *match line.level {
            Severity::Debug => &mut bucket.debug,
            Severity::Info => &mut bucket.info,
            Severity::Warn => &mut bucket.warn,
            Severity::Error => &mut bucket.error,
        } += 1;
        let same = repeated
            .entry((line.level, &line.part, &line.message))
            .or_insert_with(|| Repeated {
                level: line.level,
                part: line.part.clone(),
                message: line.message.clone(),
                count: 0,
                last_at: line.at,
                details: String::new(),
            });
        same.count += 1;
        same.last_at = line.at;
        same.details.clone_from(&line.details);
    }
    let mut repeated: Vec<_> = repeated.into_values().collect();
    repeated.sort_by_key(|entry| std::cmp::Reverse((entry.count, entry.last_at)));
    repeated.truncate(100);
    let mut buckets: Vec<_> = buckets.into_values().collect();
    // Rounding the edges can make one bucket more.
    if buckets.len() > 60 {
        buckets.remove(0);
    }
    Summary {
        step_seconds: step,
        buckets,
        parts: parts
            .into_iter()
            .map(|(name, lines)| Part {
                name: name.to_owned(),
                lines,
            })
            .collect(),
        repeated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn lines_keep_their_level_and_details_and_filter() {
        let subscriber = tracing_subscriber::registry().with(Journal);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "heya::journal", library = "Films", "journal scan finished");
            tracing::warn!(target: "heya::journal", error = %"no route", "journal lookup failed");
        });
        let wanted = |least| Wanted {
            least,
            part: None,
            text: Some("JOURNAL".into()),
        };
        let info = wanted(Severity::Info);
        let all = read(&info, None, None, None, 10);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].message, "journal lookup failed");
        assert_eq!(all[0].details, "error=no route");
        assert_eq!(all[1].details, "library=Films");
        assert_eq!(all[1].part, "journal");
        assert_eq!(read(&wanted(Severity::Warn), None, None, None, 10).len(), 1);
        let older = read(&info, None, Some(all[0].sequence), None, 10);
        assert_eq!(older.len(), 1);
        assert!(read(&info, None, None, Some(all[0].sequence), 10).is_empty());
        let counted = summary(&info);
        assert_eq!(counted.repeated.len(), 2);
        assert_eq!(counted.buckets.iter().map(|b| b.warn).sum::<u32>(), 1);
        for (written, kept) in [
            (
                "GET http://me:pw@nas/a?api_key=abc&n=1 failed",
                "GET http://***@nas/a?api_key=***&n=*** failed",
            ),
            ("(https://x.test/a?sk=abc)", "(https://x.test/a?sk=***)"),
            ("Authorization: Bearer abc.def", "Authorization: Bearer ***"),
            ("password=hunter2 token:abc", "password=*** token=***"),
            (
                "at /media/0123456789abcdef0123456789abcdef/x",
                "at /media/***/x",
            ),
            (
                "file 01a29545-00b0-7081-84c8-62cf6e98920b",
                "file 01a29545-00b0-7081-84c8-62cf6e98920b",
            ),
        ] {
            assert_eq!(scrub(written), kept);
        }
        let mut long = "é".repeat(LONGEST);
        clip(&mut long);
        assert!(long.len() <= LONGEST + '…'.len_utf8());
    }
}
