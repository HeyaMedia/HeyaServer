//! Where the time goes when a playback starts slowly.
use std::{fmt::Write, time::Instant};

/// A start under this time is not worth a line.
const SLOW_MS: u128 = 1000;

pub(super) struct Steps {
    what: &'static str,
    began: Instant,
    last: Instant,
    parts: String,
}

impl Steps {
    pub(super) fn new(what: &'static str) -> Self {
        let now = Instant::now();
        Self {
            what,
            began: now,
            last: now,
            parts: String::new(),
        }
    }

    /// The step that ends here.
    pub(super) fn done(&mut self, step: &str) {
        let now = Instant::now();
        let took = now.duration_since(self.last).as_millis();
        self.last = now;
        let _ = write!(self.parts, " {step}={took}");
    }
}

/// Also when a step fails, or the client goes away and the work ends there.
impl Drop for Steps {
    fn drop(&mut self) {
        let total_ms = self.began.elapsed().as_millis();
        if total_ms >= SLOW_MS {
            self.done("last");
            tracing::info!(
                what = self.what,
                total_ms,
                steps_ms = self.parts.trim_start(),
                "a slow start of a playback"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_step_is_named_with_its_time() {
        let mut steps = Steps::new("song");
        steps.done("choose");
        steps.done("ticket");
        let names: Vec<_> = steps
            .parts
            .split_whitespace()
            .map(|part| part.split('=').next().unwrap())
            .collect();
        assert_eq!(names, ["choose", "ticket"]);
    }
}
