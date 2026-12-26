//! How often a service is asked, and when it is left alone. A library run asks
//! one question at a time and leaves a share of the day to playback.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use reqwest::{RequestBuilder, Response, StatusCode, header::HeaderMap};

/// A service that is down or does not want this server is left alone this long.
const DOWN: Duration = Duration::from_secs(60 * 60);
/// So many failures in a row count as down.
const FAILURES: u8 = 3;
/// A refusal without a time.
const REST: Duration = Duration::from_secs(60 * 60);
const LONGEST_REST: u64 = 48 * 60 * 60;

/// Who asks: somebody who plays a title, or a library run, which can wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pace {
    Play,
    Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unanswered {
    Failed,
    /// The allowance is used up until then.
    Later(Instant),
}

#[derive(Default)]
struct Rest {
    down: Option<Instant>,
    failures: u8,
    /// Nobody asks before this.
    all: Option<Instant>,
    /// Library runs do not ask before this.
    runs: Option<Instant>,
}

pub(super) struct Gate {
    /// Between two questions of library runs.
    spacing: Duration,
    turn: tokio::sync::Mutex<Option<Instant>>,
    rest: Mutex<Rest>,
}

impl Gate {
    pub(super) const fn new(spacing: Duration) -> Self {
        Self {
            spacing,
            turn: tokio::sync::Mutex::const_new(None),
            rest: Mutex::new(Rest {
                down: None,
                failures: 0,
                all: None,
                runs: None,
            }),
        }
    }

    fn open(&self, pace: Pace, now: Instant) -> Result<(), Unanswered> {
        let rest = self.rest.lock().unwrap();
        if rest.down.is_some_and(|until| until > now) {
            return Err(Unanswered::Failed);
        }
        let until = match pace {
            Pace::Play => rest.all,
            Pace::Run => rest.all.max(rest.runs),
        };
        match until.filter(|&until| until > now) {
            Some(until) => Err(Unanswered::Later(until)),
            None => Ok(()),
        }
    }

    /// The answer, whatever it says about the title.
    pub(super) async fn send(
        &self,
        pace: Pace,
        request: RequestBuilder,
    ) -> Result<Response, Unanswered> {
        self.open(pace, Instant::now())?;
        if pace == Pace::Play {
            return self.exchange(request).await;
        }
        let mut last = self.turn.lock().await;
        if let Some(last) = *last {
            tokio::time::sleep_until((last + self.spacing).into()).await;
        }
        // The service may have refused somebody meanwhile.
        self.open(pace, Instant::now())?;
        let reply = self.exchange(request).await;
        *last = Some(Instant::now());
        reply
    }

    /// Errors are dropped here, because their text holds the address with the
    /// title's ID.
    async fn exchange(&self, request: RequestBuilder) -> Result<Response, Unanswered> {
        let Ok(response) = request.header("Accept", "application/json").send().await else {
            self.failed(Instant::now());
            return Err(Unanswered::Failed);
        };
        self.heard(response.status(), response.headers(), Instant::now())?;
        Ok(response)
    }

    fn failed(&self, now: Instant) {
        let mut rest = self.rest.lock().unwrap();
        rest.failures += 1;
        if rest.failures >= FAILURES {
            rest.failures = 0;
            rest.down = Some(now + DOWN);
        }
    }

    fn heard(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        now: Instant,
    ) -> Result<(), Unanswered> {
        if status.is_server_error() {
            self.failed(now);
            return Err(Unanswered::Failed);
        }
        let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
        let after = |seconds: Option<u64>| {
            now + seconds.map_or(REST, |s| Duration::from_secs(s.clamp(1, LONGEST_REST)))
        };
        let mut rest = self.rest.lock().unwrap();
        rest.failures = 0;
        match status {
            StatusCode::TOO_MANY_REQUESTS => {
                let until = after(number("retry-after"));
                rest.all = Some(until);
                return Err(Unanswered::Later(until));
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => {
                rest.down = Some(now + DOWN);
                return Err(Unanswered::Failed);
            }
            _ => {}
        }
        // The last tenth of the day belongs to playback.
        if let (Some(limit), Some(left)) = (
            number("x-usagelimit-limit"),
            number("x-usagelimit-remaining"),
        ) && left <= limit / 10
        {
            rest.runs = Some(after(number("x-usagelimit-reset")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(values: &[(&'static str, &str)]) -> HeaderMap {
        values
            .iter()
            .map(|(name, value)| ((*name).try_into().unwrap(), value.parse().unwrap()))
            .collect()
    }

    #[test]
    fn a_library_run_leaves_the_last_tenth_of_the_day() {
        let (gate, now) = (Gate::new(Duration::ZERO), Instant::now());
        let day = |left| {
            headers(&[
                ("X-UsageLimit-Limit", "5000"),
                ("X-UsageLimit-Remaining", left),
                ("X-UsageLimit-Reset", "7200"),
            ])
        };
        gate.heard(StatusCode::NOT_FOUND, &day("501"), now).unwrap();
        assert_eq!(gate.open(Pace::Run, now), Ok(()));
        gate.heard(StatusCode::OK, &day("500"), now).unwrap();
        let reset = now + Duration::from_secs(7200);
        assert_eq!(gate.open(Pace::Run, now), Err(Unanswered::Later(reset)));
        assert_eq!(gate.open(Pace::Play, now), Ok(()));
        assert_eq!(gate.open(Pace::Run, reset), Ok(()));
    }

    #[test]
    fn a_refusal_holds_everybody_for_the_named_time() {
        let (gate, now) = (Gate::new(Duration::ZERO), Instant::now());
        let until = now + Duration::from_secs(30);
        let refusal = headers(&[("Retry-After", "30")]);
        let refused = gate.heard(StatusCode::TOO_MANY_REQUESTS, &refusal, now);
        assert_eq!(refused, Err(Unanswered::Later(until)));
        assert_eq!(gate.open(Pace::Play, now), Err(Unanswered::Later(until)));
        assert_eq!(gate.open(Pace::Play, until), Ok(()));
    }

    #[test]
    fn a_service_that_is_down_is_left_alone() {
        let (gate, now) = (Gate::new(Duration::ZERO), Instant::now());
        for _ in 1..FAILURES {
            gate.failed(now);
        }
        assert_eq!(gate.open(Pace::Play, now), Ok(()));
        gate.failed(now);
        assert_eq!(gate.open(Pace::Play, now), Err(Unanswered::Failed));
        assert_eq!(gate.open(Pace::Play, now + DOWN), Ok(()));
        let unwanted = gate.heard(StatusCode::FORBIDDEN, &HeaderMap::new(), now);
        assert_eq!(unwanted, Err(Unanswered::Failed));
        assert_eq!(gate.open(Pace::Run, now), Err(Unanswered::Failed));
    }
}
