//! TheIntroDB and AniSkip: requests, answers and the choice between them.
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use reqwest::{Client, RequestBuilder};
use serde_json::Value;

use super::{
    anime,
    gate::{Gate, Pace, Unanswered},
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE: usize = 4 << 20;
/// A candidate for another cut of the title differs by more than this.
const TOLERANCE_MS: i64 = 10_000;
/// How an unknown duration ranks.
const UNKNOWN_DISTANCE_MS: i64 = 5_000;
const MIN_SEGMENT_MS: i64 = 1_000;

/// TheIntroDB allows 30 requests in ten seconds and 5,000 a day to a server
/// without a key. Half of the former leaves room for playback.
static THEINTRODB: Gate = Gate::new(Duration::from_millis(700));
/// AniSkip names no limit.
static ANISKIP: Gate = Gate::new(Duration::from_secs(1));

struct Bases {
    theintrodb: String,
    aniskip: String,
}

static BASES: LazyLock<Bases> = LazyLock::new(|| Bases {
    theintrodb: base("HEYA_THEINTRODB_URL", "https://api.theintrodb.org/v4"),
    aniskip: base("HEYA_ANISKIP_URL", "https://api.aniskip.com"),
});

pub(super) fn base(variable: &str, default: &str) -> String {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.into())
        .trim_end_matches('/')
        .into()
}

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .timeout(TIMEOUT)
        .user_agent("heya")
        .referer(false)
        .build()
        .ok()
});

pub(super) fn client() -> Option<&'static Client> {
    CLIENT.as_ref()
}

/// The order is the preference between equal candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source {
    TheIntroDb,
    AniSkip,
}

impl Source {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::TheIntroDb => "theintrodb",
            Self::AniSkip => "aniskip",
        }
    }
}

#[derive(Debug, PartialEq)]
struct Candidate {
    kind: &'static str,
    start_ms: i64,
    /// Absent when the segment runs to the end.
    end_ms: Option<i64>,
    /// Zero when unknown.
    duration_ms: i64,
    submissions: i64,
    source: Source,
}

#[derive(Debug, PartialEq)]
pub(super) struct Segment {
    pub kind: &'static str,
    pub start_ms: i64,
    pub end_ms: i64,
    pub source: Source,
}

#[derive(Default)]
pub(super) struct Ids {
    tmdb: Option<u64>,
    imdb: Option<String>,
    tvdb: Option<u64>,
    anidb: Option<u64>,
}

impl Ids {
    pub(super) fn new(rows: &[(String, String)]) -> Self {
        let mut ids = Self::default();
        for (key, value) in rows {
            let number = value.trim().parse().ok().filter(|&n| n > 0);
            match key.as_str() {
                "tmdb" => ids.tmdb = number,
                "tvdb" => ids.tvdb = number,
                "anidb" => ids.anidb = number,
                "imdb" => {
                    ids.imdb = Some(value.trim().to_owned()).filter(|value| {
                        value.strip_prefix("tt").is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                        })
                    })
                }
                _ => {}
            }
        }
        ids
    }

    fn public(&self) -> bool {
        self.tmdb.is_some() || self.tvdb.is_some() || self.imdb.is_some()
    }
}

pub(super) struct Work {
    pub ids: Ids,
    pub anime: bool,
    /// Season and episode numbers. Absent for a movie.
    pub episode: Option<(i32, i32)>,
    /// The numbers follow TVDB's order. Otherwise they are TMDB's.
    pub tvdb_order: bool,
    pub duration_ms: i64,
}

impl Work {
    /// Whether any service can be asked about this title.
    pub(super) fn usable(&self) -> bool {
        self.ids.public() || self.anime && self.episode.is_some() && self.ids.anidb.is_some()
    }
}

/// Ask every service that knows this kind of ID. A library run waits for a
/// service that rests, unless the others gave the intro and the credits.
pub(super) async fn fetch(work: &Work, pace: Pace) -> Result<Vec<Segment>, Unanswered> {
    let (mut mapped, mut failed) = (None, false);
    if work.anime
        && let Some((season, episode)) = work.episode
    {
        match anime::map(work.ids.tvdb, work.ids.anidb, season, episode).await {
            Ok(found) => mapped = found,
            Err(()) => failed = true,
        }
    }
    let (first, second) = tokio::join!(
        theintrodb(work, pace),
        aniskip(mapped, work.duration_ms, pace)
    );
    let (mut candidates, mut later) = (Vec::new(), None::<Instant>);
    for reply in [first, second].into_iter().flatten() {
        match reply {
            Ok(found) => candidates.extend(found),
            Err(Unanswered::Failed) => failed = true,
            Err(Unanswered::Later(until)) => later = later.max(Some(until)),
        }
    }
    let selected = select(candidates, work.duration_ms);
    let complete = !["intro", "credits"]
        .iter()
        .any(|&kind| selected.iter().all(|segment| segment.kind != kind));
    if let Some(until) = later
        && (selected.is_empty() || pace == Pace::Run && !complete)
    {
        return Err(Unanswered::Later(until));
    }
    if failed && selected.is_empty() {
        return Err(Unanswered::Failed);
    }
    Ok(selected)
}

/// A service that was not asked gives `None`.
type Reply = Option<Result<Vec<Candidate>, Unanswered>>;

async fn theintrodb(work: &Work, pace: Pace) -> Reply {
    let ids = &work.ids;
    let tmdb = ids.tmdb.map(|id| ("tmdb_id", id.to_string()));
    let tvdb = ids.tvdb.map(|id| ("tvdb_id", id.to_string()));
    // The service reads season and episode numbers in the order of the ID's provider.
    let (name, id) = if work.tvdb_order {
        tvdb.or(tmdb)
    } else {
        tmdb.or(tvdb)
    }
    .or_else(|| ids.imdb.clone().map(|id| ("imdb_id", id)))?;
    let mut query = vec![(name, id)];
    if let Some((season, episode)) = work.episode {
        query.push(("season", season.to_string()));
        query.push(("episode", episode.to_string()));
    }
    query.push(("duration_ms", work.duration_ms.to_string()));
    // Without a match, the service answers with another cut. The details say which.
    query.push(("details", "true".into()));
    let request = client()?
        .get(format!("{}/media", BASES.theintrodb))
        .query(&query);
    Some(
        answer(&THEINTRODB, pace, request)
            .await
            .map(|body| body.map(|body| from_theintrodb(&body)).unwrap_or_default()),
    )
}

async fn aniskip(mapped: Option<anime::Mapped>, duration_ms: i64, pace: Pace) -> Reply {
    let mapped = mapped?;
    let mut query: Vec<(&str, String)> = ["op", "ed", "mixed-op", "mixed-ed", "recap"]
        .map(|kind| ("types[]", kind.to_owned()))
        .into();
    query.push((
        "episodeLength",
        format!("{:.3}", duration_ms as f64 / 1000.0),
    ));
    let request = client()?
        .get(format!(
            "{}/v2/skip-times/{}/{}",
            BASES.aniskip, mapped.mal, mapped.episode
        ))
        .query(&query);
    Some(
        answer(&ANISKIP, pace, request)
            .await
            .map(|body| body.map(|body| from_aniskip(&body)).unwrap_or_default()),
    )
}

/// The JSON answer, or `None` when the service does not know the title.
async fn answer(
    gate: &Gate,
    pace: Pace,
    request: RequestBuilder,
) -> Result<Option<Value>, Unanswered> {
    let response = gate.send(pace, request).await?;
    let status = response.status();
    if status.is_client_error() {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(Unanswered::Failed);
    }
    let body = body(response, MAX_RESPONSE)
        .await
        .map_err(|()| Unanswered::Failed)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| Unanswered::Failed)
}

pub(super) async fn body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ()> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(drop)? {
        if body.len() + chunk.len() > limit {
            return Err(());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn stamps<'a>(media: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    media[key].as_array().into_iter().flatten()
}

fn from_theintrodb(body: &Value) -> Vec<Candidate> {
    let mut found = Vec::new();
    let duration_ms = body["group_duration_ms"].as_i64().unwrap_or(0);
    for kind in ["intro", "recap", "credits", "preview"] {
        for stamp in stamps(body, kind) {
            let start = stamp["start_ms"].as_i64();
            let end = stamp["end_ms"].as_i64();
            // Credits and previews may run to the end. Intros and recaps may
            // start at zero.
            let (start_ms, end_ms) = if matches!(kind, "credits" | "preview") {
                let Some(start) = start else { continue };
                (start, end.filter(|&end| end > start))
            } else {
                let start = start.unwrap_or(0);
                let Some(end) = end.filter(|&end| end > start) else {
                    continue;
                };
                (start, Some(end))
            };
            found.push(Candidate {
                kind,
                start_ms,
                end_ms,
                duration_ms,
                submissions: stamp["submission_count"].as_i64().unwrap_or(0),
                source: Source::TheIntroDb,
            });
        }
    }
    found
}

fn from_aniskip(body: &Value) -> Vec<Candidate> {
    if body["found"] != true {
        return Vec::new();
    }
    let milliseconds = |value: &Value| value.as_f64().map(|seconds| (seconds * 1000.0) as i64);
    stamps(body, "results")
        .filter_map(|result| {
            let kind = match result["skipType"].as_str()? {
                "op" | "mixed-op" => "intro",
                "ed" | "mixed-ed" => "credits",
                "recap" => "recap",
                _ => return None,
            };
            let start_ms = milliseconds(&result["interval"]["startTime"])?;
            let end_ms = milliseconds(&result["interval"]["endTime"])?;
            (end_ms > start_ms).then(|| Candidate {
                kind,
                start_ms,
                end_ms: Some(end_ms),
                duration_ms: milliseconds(&result["episodeLength"]).unwrap_or(0),
                submissions: 0,
                source: Source::AniSkip,
            })
        })
        .collect()
}

/// The best candidate of each kind for a file of this length: the closest
/// duration, then the most submissions, then the preferred service.
fn select(candidates: Vec<Candidate>, duration_ms: i64) -> Vec<Segment> {
    let mut best: Vec<((i64, i64, Source), Segment)> = Vec::new();
    for candidate in candidates {
        let end = candidate.end_ms.unwrap_or(duration_ms);
        // A preview near the start is a trailer of something else.
        if candidate.kind == "preview" && candidate.start_ms < duration_ms / 2 {
            continue;
        }
        if candidate.start_ms < 0
            || candidate.start_ms >= duration_ms
            || end.saturating_sub(candidate.start_ms) < MIN_SEGMENT_MS
        {
            continue;
        }
        let distance = if candidate.duration_ms == 0 {
            UNKNOWN_DISTANCE_MS
        } else {
            candidate
                .duration_ms
                .abs_diff(duration_ms)
                .min(i64::MAX as u64) as i64
        };
        if distance > TOLERANCE_MS {
            continue;
        }
        let rank = (distance, -candidate.submissions, candidate.source);
        let segment = Segment {
            kind: candidate.kind,
            start_ms: candidate.start_ms,
            end_ms: end.min(duration_ms),
            source: candidate.source,
        };
        match best.iter_mut().find(|(_, held)| held.kind == segment.kind) {
            Some(held) if rank < held.0 => *held = (rank, segment),
            Some(_) => {}
            None => best.push((rank, segment)),
        }
    }
    let mut selected: Vec<_> = best.into_iter().map(|(_, segment)| segment).collect();
    selected.sort_by_key(|segment| segment.start_ms);
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn times(found: &[Candidate]) -> Vec<(&str, i64, Option<i64>)> {
        found
            .iter()
            .map(|c| (c.kind, c.start_ms, c.end_ms))
            .collect()
    }

    #[test]
    fn theintrodb_bounds_intros_and_leaves_credits_open() {
        let found = from_theintrodb(&json!({
            "group_duration_ms": 640000,
            "intro": [{"start_ms": null, "end_ms": 30000, "submission_count": 4}, {"start_ms": 5000, "end_ms": null}],
            "recap": [{"start_ms": 100, "end_ms": 100}],
            "credits": [{"start_ms": 500000, "end_ms": null}, {"start_ms": null, "end_ms": 9},
                        {"start_ms": 600000, "end_ms": 1}],
            "preview": [{"start_ms": 1, "end_ms": 2}]
        }));
        assert_eq!(
            times(&found),
            [
                ("intro", 0, Some(30000)),
                ("credits", 500000, None),
                ("credits", 600000, None),
                ("preview", 1, Some(2))
            ]
        );
        assert_eq!((found[0].duration_ms, found[0].submissions), (640000, 4));
        // The times of a longer cut do not fit this file.
        assert!(select(found, 500_000).is_empty());
    }

    #[test]
    fn aniskip_maps_openings_and_endings() {
        let result = |kind: &str, start: f64, end: f64| {
            json!({"skipType": kind, "interval": {"startTime": start, "endTime": end},
                   "episodeLength": 1420.5})
        };
        let found = from_aniskip(&json!({"found": true, "results": [
            result("mixed-op", 1.5, 91.5), result("ed", 1300.0, 1390.0),
            result("recap", 0.0, 1.0), result("other", 1.0, 2.0), result("op", 5.0, 5.0)
        ]}));
        assert_eq!(
            times(&found),
            [
                ("intro", 1500, Some(91500)),
                ("credits", 1300000, Some(1390000)),
                ("recap", 0, Some(1000))
            ]
        );
        assert_eq!(found[0].duration_ms, 1420500);
        assert!(from_aniskip(&json!({"found": false})).is_empty());
    }

    fn candidate(
        source: Source,
        start_ms: i64,
        end_ms: Option<i64>,
        duration_ms: i64,
        submissions: i64,
    ) -> Candidate {
        Candidate {
            kind: "intro",
            start_ms,
            end_ms,
            duration_ms,
            submissions,
            source,
        }
    }

    fn winner(candidates: Vec<Candidate>) -> Option<(i64, i64)> {
        select(candidates, 100_000)
            .first()
            .map(|s| (s.start_ms, s.end_ms))
    }

    #[test]
    fn scoring_prefers_duration_then_submissions_then_source() {
        use Source::*;
        // Ten seconds off is still the same cut. More is not.
        let at = |duration| vec![candidate(AniSkip, 1000, Some(9000), duration, 0)];
        assert!(winner(at(110_000)).is_some());
        assert!(winner(at(110_001)).is_none());
        // An unknown duration ranks as five seconds off.
        let unknown = || candidate(TheIntroDb, 1000, Some(9000), 0, 0);
        let near = candidate(AniSkip, 2000, Some(9000), 104_999, 0);
        let far = candidate(AniSkip, 2000, Some(9000), 105_001, 9);
        assert_eq!(winner(vec![unknown(), near]), Some((2000, 9000)));
        assert_eq!(winner(vec![far, unknown()]), Some((1000, 9000)));
        let few = candidate(TheIntroDb, 1000, Some(9000), 100_000, 1);
        let many = candidate(AniSkip, 3000, Some(9000), 100_000, 2);
        assert_eq!(winner(vec![few, many]), Some((3000, 9000)));
        let second = candidate(AniSkip, 4000, Some(9000), 0, 0);
        assert_eq!(winner(vec![second, unknown()]), Some((1000, 9000)));
    }

    #[test]
    fn scoring_fits_segments_to_the_file() {
        let one = |start, end| vec![candidate(Source::TheIntroDb, start, end, 0, 0)];
        assert_eq!(winner(one(90_000, None)), Some((90_000, 100_000)));
        assert_eq!(winner(one(90_000, Some(120_000))), Some((90_000, 100_000)));
        assert_eq!(winner(one(-1, Some(9000))), None);
        assert_eq!(winner(one(1000, Some(1999))), None);
        assert_eq!(winner(one(100_000, Some(120_000))), None);
        assert_eq!(winner(one(99_500, None)), None);
    }
}
