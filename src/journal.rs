//! The last server log lines, kept in memory for administrators. A restart
//! clears them. The process log on stderr remains the full record.
use std::{
    collections::VecDeque,
    fmt::{Debug, Write},
    sync::{LazyLock, Mutex, OnceLock},
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing_subscriber::{EnvFilter, Layer, Registry, layer::Context, reload};

const KEPT: usize = 2_000;
const LONGEST: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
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
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => Severity::Error,
            tracing::Level::WARN => Severity::Warn,
            tracing::Level::INFO => Severity::Info,
            _ => Severity::Debug,
        };
        let mut text = Text::default();
        event.record(&mut text);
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

/// Matching lines, newest first.
pub fn read(
    least: Severity,
    text: Option<&str>,
    before: Option<u64>,
    after: Option<u64>,
    limit: usize,
) -> Vec<Line> {
    let wanted = text.map(str::to_lowercase).filter(|text| !text.is_empty());
    ring()
        .lines
        .iter()
        .rev()
        .take_while(|line| after.is_none_or(|after| line.sequence > after))
        .filter(|line| before.is_none_or(|before| line.sequence < before) && line.level >= least)
        .filter(|line| {
            wanted.as_ref().is_none_or(|wanted| {
                [&line.message, &line.details, &line.source]
                    .iter()
                    .any(|part| part.to_lowercase().contains(wanted))
            })
        })
        .take(limit)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn lines_keep_their_level_and_details_and_filter() {
        let subscriber = tracing_subscriber::registry().with(Journal);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(library = "Films", "journal scan finished");
            tracing::warn!(error = %"no route", "journal lookup failed");
        });
        let all = read(Severity::Info, Some("JOURNAL"), None, None, 10);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].message, "journal lookup failed");
        assert_eq!(all[0].details, "error=no route");
        assert_eq!(all[1].details, "library=Films");
        assert_eq!(
            read(Severity::Warn, Some("journal"), None, None, 10).len(),
            1
        );
        assert_eq!(
            read(
                Severity::Info,
                Some("journal"),
                Some(all[0].sequence),
                None,
                10
            )
            .len(),
            1
        );
        assert!(
            read(
                Severity::Info,
                Some("journal"),
                None,
                Some(all[0].sequence),
                10
            )
            .is_empty()
        );
        let mut long = "é".repeat(LONGEST);
        clip(&mut long);
        assert!(long.len() <= LONGEST + '…'.len_utf8());
    }
}
