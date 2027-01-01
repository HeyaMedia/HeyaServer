//! The public services that give lyrics. Each is asked with the artist, title,
//! album, length and ISRC of a song, and with nothing about the server or the
//! listener.

use std::{
    collections::HashSet,
    sync::LazyLock,
    time::{Duration, Instant},
};

use reqwest::{Client, Response, StatusCode, Url, header};
use serde_json::Value;
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

use super::{LyricLine, parse, timed};

const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RESPONSE: usize = 4 << 20;
pub(super) const MAX_BODY: usize = 1 << 20;
/// How long a question may wait for its turn.
const PATIENCE: Duration = Duration::from_secs(3);
/// The most that two lengths of one recording differ by. Times fit only then.
const SAME_LENGTH_MS: i64 = 2_500;
/// The words of a longer or shorter version are still the same.
const SAME_WORDS: f64 = 0.10;
/// So many of one service are kept to choose from.
const KEPT: usize = 3;
/// Words that set one version of a song apart from another.
const VERSIONS: [&str; 5] = ["live", "remix", "instrumental", "cover", "karaoke"];

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .timeout(TIMEOUT)
        .user_agent(concat!("Heya/", env!("HEYA_SERVER_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
    Unison,
    Lrclib,
}

/// Their names, the preferred one first.
pub const NAMES: [&str; 2] = ["unison", "lrclib"];

/// When a service may be asked again. One for the whole server.
#[derive(Default)]
struct Pace(Mutex<Option<Instant>>);

static UNISON: Pace = Pace(Mutex::const_new(None));
static LRCLIB: Pace = Pace(Mutex::const_new(None));

impl Source {
    /// The order between two that are equally good.
    pub(super) const ALL: [Self; 2] = [Self::Unison, Self::Lrclib];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Unison => "unison",
            Self::Lrclib => "lrclib",
        }
    }

    pub(super) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.name() == name)
    }

    fn pace(self) -> (&'static Pace, Duration) {
        match self {
            Self::Unison => (&UNISON, Duration::from_millis(500)),
            // An unknown client may ask about 45 times a minute.
            Self::Lrclib => (&LRCLIB, Duration::from_millis(1_400)),
        }
    }

    fn base(self) -> String {
        let (variable, default) = match self {
            Self::Unison => ("HEYA_UNISON_URL", "https://unison.betterlyrics.org"),
            Self::Lrclib => ("HEYA_LRCLIB_URL", "https://lrclib.net"),
        };
        std::env::var(variable)
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.into())
            .trim_end_matches('/')
            .into()
    }

    /// What it has for this song, the best first. `etag` is that of the last
    /// answer.
    pub(super) async fn ask(self, song: &Song, etag: Option<&str>) -> Answer {
        match self {
            Self::Unison => unison(song, etag).await,
            Self::Lrclib => lrclib(song).await,
        }
    }
}

/// The song as its file names it.
#[derive(Clone, Debug)]
pub(super) struct Song {
    pub(super) artist: String,
    pub(super) title: String,
    pub(super) album: Option<String>,
    pub(super) duration_ms: i64,
    pub(super) isrc: Option<String>,
    pub(super) lrclib_id: Option<u64>,
}

impl Song {
    pub(super) fn usable(&self) -> bool {
        let fits = |text: &str| !text.trim().is_empty() && text.len() <= 512;
        fits(&self.artist)
            && fits(&self.title)
            && self.album.as_ref().is_none_or(|album| album.len() <= 512)
            && (1_000..=14_400_000).contains(&self.duration_ms)
    }

    /// What the answers depend on. After a change they are asked for again.
    pub(super) fn asked_for(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            fold(&self.artist),
            fold(&self.title),
            fold(self.album.as_deref().unwrap_or_default()),
            self.seconds(),
            self.isrc.as_deref().unwrap_or_default()
        )
    }

    fn seconds(&self) -> i64 {
        (self.duration_ms + 500) / 1000
    }
}

/// The country, owner, year and number of a recording, without hyphens.
pub(super) fn isrc(text: &str) -> Option<String> {
    let text: String = text
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    let bytes = text.as_bytes();
    (bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit))
    .then_some(text)
}

/// How exactly the lines follow the song. The best comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Timing {
    Word,
    Line,
    Plain,
    Instrumental,
    Missing,
}

impl Timing {
    const ALL: [Self; 5] = [
        Self::Word,
        Self::Line,
        Self::Plain,
        Self::Instrumental,
        Self::Missing,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Word => "word",
            Self::Line => "line",
            Self::Plain => "plain",
            Self::Instrumental => "instrumental",
            Self::Missing => "missing",
        }
    }

    pub(super) fn named(name: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|timing| timing.name() == name)
            .unwrap_or(Self::Missing)
    }

    pub(super) fn of(lines: &[LyricLine]) -> Self {
        if lines.iter().any(|line| !line.words.is_empty()) {
            Self::Word
        } else if lines.iter().any(|line| line.at_ms.is_some()) {
            Self::Line
        } else if lines.is_empty() {
            Self::Missing
        } else {
            Self::Plain
        }
    }
}

/// Read a kept text again.
pub(super) fn lines(format: &str, body: &str) -> Option<Vec<LyricLine>> {
    match format {
        "ttml" => timed::ttml(body),
        "lyricsfile" => timed::lyricsfile(body),
        // Plain text can hold brackets that look like times.
        "plain" => parse(body).map(|mut lines| {
            for line in &mut lines {
                line.at_ms = None;
                line.words.clear();
            }
            lines
        }),
        _ => parse(body),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Found {
    pub(super) remote_id: String,
    pub(super) timing: Timing,
    pub(super) format: Option<&'static str>,
    pub(super) body: Option<String>,
    pub(super) etag: Option<String>,
    pub(super) title: Option<String>,
    pub(super) duration_ms: Option<i64>,
    pub(super) credit_name: Option<String>,
    pub(super) credit_url: Option<String>,
    pub(super) song_url: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Answer {
    /// Nothing changed since the last answer.
    Same,
    /// None, when the service has nothing that fits.
    Found(Vec<Found>),
    /// Nobody answered, or it is not our turn yet. Says nothing about the song.
    Later,
}

/// Tags often carry typographic hyphens and apostrophes. The records mostly
/// use the ones of the keyboard.
fn plain(text: &str) -> String {
    text.nfc()
        .collect::<String>()
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(
            ['\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2212}'],
            "-",
        )
}

/// Text as compared: one Unicode form, lower case and single spaces.
fn fold(text: &str) -> String {
    plain(text)
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// One question in its turn. `None` when it cannot be answered now.
async fn get(
    source: Source,
    path: &str,
    params: &[(&str, &str)],
    etag: Option<&str>,
) -> Option<Response> {
    let (pace, interval) = source.pace();
    let start = {
        let mut next = pace.0.lock().await;
        let now = Instant::now();
        let start = next.unwrap_or(now).max(now);
        if start - now > PATIENCE {
            return None;
        }
        *next = Some(start + interval);
        start
    };
    tokio::time::sleep_until(start.into()).await;
    let url = Url::parse_with_params(&format!("{}{path}", source.base()), params).ok()?;
    let mut request = CLIENT.as_ref()?.get(url);
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await.ok()?;
    let status = response.status();
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        let wait = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok())
            .unwrap_or(60)
            .clamp(1, 3_600);
        let until = Instant::now() + Duration::from_secs(wait);
        let mut next = pace.0.lock().await;
        *next = Some(next.map_or(until, |next| next.max(until)));
        tracing::info!(service = source.name(), wait, "lyrics service asks to wait");
        return None;
    }
    Some(response)
}

async fn body(mut response: Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty() && text.len() <= MAX_BODY && !text.contains('\0'))
}

fn short(value: &Value, most: usize) -> Option<String> {
    let text = value.as_str()?.trim();
    let clean = !text.is_empty() && text.len() <= most && !text.contains(char::is_control);
    clean.then(|| text.to_owned())
}

/// A part of an address that a service names.
fn token(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| {
        (1..=128).contains(&text.len())
            && text
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

/// Whether the times of these lines can belong to a song of this length.
fn inside(lines: &[LyricLine], duration_ms: i64) -> bool {
    lines
        .iter()
        .filter_map(|line| line.at_ms)
        .all(|at| at <= duration_ms + SAME_LENGTH_MS)
}

async fn unison(song: &Song, etag: Option<&str>) -> Answer {
    let seconds = song.seconds().to_string();
    let (title, artist) = (plain(&song.title), plain(&song.artist));
    let mut params = vec![
        ("song", title.as_str()),
        ("artist", artist.as_str()),
        ("duration", seconds.as_str()),
    ];
    if let Some(isrc) = &song.isrc {
        params.push(("isrc", isrc));
    }
    let Some(response) = get(Source::Unison, "/lyrics", &params, etag).await else {
        return Answer::Later;
    };
    match response.status() {
        StatusCode::NOT_MODIFIED if etag.is_some() => return Answer::Same,
        StatusCode::NOT_FOUND => return Answer::Found(Vec::new()),
        StatusCode::OK => {}
        _ => return Answer::Later,
    }
    let tag = response
        .headers()
        .get(header::ETAG)
        .and_then(|tag| tag.to_str().ok())
        .filter(|tag| tag.len() <= 200)
        .map(str::to_owned);
    let Some(body) = body(response).await else {
        return Answer::Later;
    };
    Answer::Found(from_unison(&body["data"], song, tag).into_iter().collect())
}

/// Community lyrics may be shown only with thanks to the person who sent them
/// and to Unison, both with a link. One without them is not used.
fn from_unison(row: &Value, song: &Song, etag: Option<String>) -> Option<Found> {
    let same = |value: &Value, wanted: &str| {
        value
            .as_str()
            .is_some_and(|value| fold(value) == fold(wanted))
    };
    // The code of the recording is enough. Otherwise both names must agree.
    let known = song.isrc.is_some() && row["matchedBy"] == "isrc";
    if row["hidden"] == true
        || !known && !(same(&row["song"], &song.title) && same(&row["artist"], &song.artist))
    {
        return None;
    }
    let format = match row["format"].as_str()? {
        "ttml" => "ttml",
        "lrc" => "lrc",
        "plain" => "plain",
        _ => return None,
    };
    let body = text(&row["lyrics"])?;
    let lines = lines(format, body).filter(|lines| inside(lines, song.duration_ms))?;
    let submitter = &row["submitter"];
    let origin = "https://unison.betterlyrics.org";
    Some(Found {
        remote_id: row["id"].as_u64()?.to_string(),
        timing: Timing::of(&lines),
        format: Some(format),
        body: Some(body.to_owned()),
        etag,
        title: short(&row["song"], 1024),
        duration_ms: None,
        credit_name: Some(short(&submitter["displayName"], 200)?),
        credit_url: Some(format!("{origin}/curator/{}", token(&submitter["keyId"])?)),
        song_url: Some(format!("{origin}/song/{}", token(&row["videoId"])?)),
    })
}

fn matches_hint(hits: &[Value], song: &Song, id: u64) -> bool {
    hits.len() == 1 && hits[0]["id"].as_u64() == Some(id) && !choose(hits, song).is_empty()
}

async fn lrclib(song: &Song) -> Answer {
    let seconds = song.seconds().to_string();
    let (title, artist) = (plain(&song.title), plain(&song.artist));
    let album = song.album.as_deref().filter(|album| !album.is_empty());
    let mut rows = Vec::new();
    // A cached ID saves the signature lookup. The file still has to match,
    // and a stale or incorrect ID falls back to the usual lookup.
    if let Some(id) = song.lrclib_id.filter(|id| *id > 0)
        && let Some(hits) = records(&format!("/api/get/{id}"), &[]).await
        && matches_hint(&hits, song, id)
    {
        rows = hits;
    }
    // The exact record can be missing in a search, which has 20 answers.
    if rows.is_empty()
        && let Some(album) = album.map(plain)
    {
        let params = [
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
            ("album_name", album.as_str()),
            ("duration", seconds.as_str()),
        ];
        match records("/api/get", &params).await {
            Some(found) => rows = found,
            None => return Answer::Later,
        }
    }
    let exact = choose(&rows, song);
    if exact.first().is_none_or(|best| best.timing != Timing::Word) {
        let params = [
            ("track_name", title.as_str()),
            ("artist_name", artist.as_str()),
        ];
        match records("/api/search", &params).await {
            Some(found) => rows.extend(found),
            // What is there already is better than nothing.
            None if exact.is_empty() => return Answer::Later,
            None => return Answer::Found(exact),
        }
    }
    Answer::Found(choose(&rows, song))
}

/// The records of one answer. No record is an empty list.
async fn records(path: &str, params: &[(&str, &str)]) -> Option<Vec<Value>> {
    let response = get(Source::Lrclib, path, params, None).await?;
    match response.status() {
        StatusCode::NOT_FOUND => Some(Vec::new()),
        StatusCode::OK => match body(response).await? {
            Value::Array(rows) => Some(rows),
            row => Some(vec![row]),
        },
        _ => None,
    }
}

/// The words of a title or an album that name a version.
fn versions(text: &str) -> HashSet<&'static str> {
    let text = fold(text);
    text.split(|c: char| !c.is_alphanumeric())
        .filter_map(|word| VERSIONS.into_iter().find(|version| *version == word))
        .collect()
}

/// Whether plain text opens with the heading of something else: a page about a
/// soundtrack, or another artist and title.
fn other_heading(text: &str, song: &Song) -> bool {
    let (artist, title) = (fold(&song.artist), fold(&song.title));
    let ours = |part: &str| part == artist || part == title;
    text.lines()
        .map(fold)
        .filter(|line| !line.is_empty())
        .take(2)
        .enumerate()
        .any(|(number, line)| {
            let other = |key: &str, wanted: &str| {
                line.strip_prefix(key)
                    .is_some_and(|value| value.trim() != wanted)
            };
            line.contains("soundtrack")
                || line == "miscellaneous"
                || other("artist:", &artist)
                || other("title:", &title)
                || (number == 0
                    && [" - ", " / "]
                        .iter()
                        .filter_map(|dash| line.split_once(dash))
                        .any(|(a, b)| ours(a) != ours(b)))
        })
}

/// The records of this song, the best first. No match is better than the words
/// of another song.
fn choose(rows: &[Value], song: &Song) -> Vec<Found> {
    let same = |value: &Value, wanted: &str| {
        value
            .as_str()
            .is_some_and(|value| fold(value) == fold(wanted))
    };
    let ours = versions(&format!(
        "{} {}",
        song.title,
        song.album.as_deref().unwrap_or_default()
    ));
    let mut found: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let album = song
                .album
                .as_deref()
                .is_some_and(|album| same(&row["albumName"], album));
            if !same(&row["trackName"], &song.title) || !same(&row["artistName"], &song.artist) {
                return None;
            }
            // Another album can hold the song without its singer, or live.
            let theirs = versions(row["albumName"].as_str().unwrap_or_default());
            if !album && !theirs.is_subset(&ours) {
                return None;
            }
            let duration_ms = (row["duration"]
                .as_f64()
                .filter(|s| (1.0..=14_400.0).contains(s))?
                * 1000.0) as i64;
            let off = (duration_ms - song.duration_ms).abs();
            let (timing, format, body) = read(row, song, off, album)?;
            let rank = (timing, !album, off);
            Some((
                rank,
                Found {
                    remote_id: row["id"].as_u64()?.to_string(),
                    timing,
                    format,
                    body: body.map(str::to_owned),
                    etag: None,
                    title: short(&row["trackName"], 1024),
                    duration_ms: Some(duration_ms),
                    credit_name: None,
                    credit_url: None,
                    song_url: None,
                },
            ))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    // Many records hold the same text.
    let mut seen = HashSet::new();
    found
        .into_iter()
        .map(|(_, found)| found)
        .filter(|found| {
            let said = found
                .format
                .zip(found.body.as_deref())
                .and_then(|(format, body)| lines(format, body))
                .map(|lines| {
                    let lines = lines.into_iter().map(|line| fold(&line.text));
                    lines.collect::<Vec<_>>().join("\n")
                });
            seen.insert((found.timing, said))
        })
        .take(KEPT)
        .collect()
}

type Text<'a> = (Timing, Option<&'static str>, Option<&'a str>);

/// The best text of a record for a song whose length is this far off. Times
/// need the same length, words do not.
fn read<'a>(row: &'a Value, song: &Song, off: i64, album: bool) -> Option<Text<'a>> {
    if off <= SAME_LENGTH_MS {
        for (key, format) in [("lyricsfile", "lyricsfile"), ("syncedLyrics", "lrc")] {
            // The file of a record without word times says no more than the LRC.
            if key == "lyricsfile" && row["hasWordSync"] != true {
                continue;
            }
            if let Some(body) = text(&row[key])
                && let Some(lines) = lines(format, body)
                && lines.iter().any(|line| line.at_ms.is_some())
                && inside(&lines, song.duration_ms)
            {
                return Some((Timing::of(&lines), Some(format), Some(body)));
            }
        }
    }
    if off as f64 <= song.duration_ms as f64 * SAME_WORDS
        && let Some(body) = text(&row["plainLyrics"])
        && !other_heading(body, song)
        && lines("plain", body).is_some()
    {
        return Some((Timing::Plain, Some("plain"), Some(body)));
    }
    // Another album can hold the song without its singer.
    (row["instrumental"] == true && album && off <= SAME_LENGTH_MS).then_some((
        Timing::Instrumental,
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn song() -> Song {
        Song {
            artist: "The Testers".into(),
            title: "Don\u{2019}t Wait".into(),
            album: Some("First".into()),
            duration_ms: 200_000,
            isrc: Some("ZZAAA2400001".into()),
            lrclib_id: None,
        }
    }

    fn row(id: u64, album: &str, seconds: f64) -> Value {
        json!({
            "id": id, "trackName": "Don't  Wait", "artistName": "the testers",
            "albumName": album, "duration": seconds, "instrumental": false,
            "hasWordSync": false, "plainLyrics": "One two\nThree", "syncedLyrics": null,
            "lyricsfile": "version: '1.0'\nlines: []\n",
        })
    }

    #[test]
    fn an_indexed_id_still_needs_a_matching_song() {
        let song = song();
        let right = row(9, "First", 200.0);
        assert!(matches_hint(std::slice::from_ref(&right), &song, 9));
        assert!(!matches_hint(std::slice::from_ref(&right), &song, 10));
        assert!(!matches_hint(&[], &song, 9));
        assert!(!matches_hint(&[row(9, "First", 130.0)], &song, 9));
        let other = with(right, "artistName", json!("A different band"));
        assert!(!matches_hint(&[other], &song, 9));
    }

    fn with(mut row: Value, key: &str, value: Value) -> Value {
        row[key] = value;
        row
    }

    const WORDS: &str = concat!(
        "lines:\n- text: One two\n  start_ms: 1000\n  words:\n",
        "  - text: 'One '\n    start_ms: 1000\n  - text: two\n    start_ms: 1400\n"
    );

    fn picked(rows: &[Value]) -> Vec<(String, Timing)> {
        choose(rows, &song())
            .into_iter()
            .map(|found| (found.remote_id, found.timing))
            .collect()
    }

    #[test]
    fn the_best_timing_comes_first() {
        let line = |id, album, seconds| {
            with(
                row(id, album, seconds),
                "syncedLyrics",
                json!("[00:01.00]One two"),
            )
        };
        let word = with(row(3, "Other", 201.0), "lyricsfile", json!(WORDS));
        let word = with(word, "hasWordSync", json!(true));
        let rows = [
            row(1, "First", 200.0),
            line(2, "First", 200.0),
            word,
            // The same text as number 2.
            line(4, "Second", 200.0),
        ];
        assert_eq!(
            picked(&rows),
            [
                ("3".into(), Timing::Word),
                ("2".into(), Timing::Line),
                ("1".into(), Timing::Plain)
            ]
        );
    }

    #[test]
    fn times_need_the_same_length_and_words_nearly() {
        let line = |seconds| {
            with(
                row(1, "First", seconds),
                "syncedLyrics",
                json!("[00:01.00]One two"),
            )
        };
        assert_eq!(picked(&[line(202.0)])[0].1, Timing::Line);
        assert_eq!(picked(&[line(215.0)])[0].1, Timing::Plain);
        assert!(picked(&[line(225.0)]).is_empty());
        // Times behind the end belong to something else.
        let late = with(
            row(1, "First", 200.0),
            "syncedLyrics",
            json!("[05:00.00]One two"),
        );
        assert_eq!(picked(&[late])[0].1, Timing::Plain);
    }

    #[test]
    fn another_song_or_version_is_no_match() {
        for (key, value) in [
            ("trackName", json!("Don't Wait (Remix)")),
            ("artistName", json!("Others")),
            ("albumName", json!("Live in Town")),
            ("duration", json!(null)),
            ("duration", json!(-3)),
            ("plainLyrics", json!("The Testers - Something\nLa la")),
            ("plainLyrics", json!("")),
            ("id", json!("x")),
        ] {
            let row = with(row(1, "First", 200.0), key, value.clone());
            assert!(picked(&[row]).is_empty(), "{key} {value}");
        }
        // A dash alone is no heading.
        let sung = json!("Slowly - very slowly\nLa la");
        assert_eq!(
            picked(&[with(row(1, "First", 200.0), "plainLyrics", sung)]).len(),
            1
        );
        let silent = |album| {
            let row = with(row(1, album, 200.0), "plainLyrics", json!(null));
            with(row, "instrumental", json!(true))
        };
        assert_eq!(picked(&[silent("First")])[0].1, Timing::Instrumental);
        assert!(picked(&[silent("Second")]).is_empty());
    }

    #[test]
    fn community_lyrics_need_their_thanks() {
        let row = json!({
            "id": 7, "videoId": "a-B_9", "song": "Don't Wait", "artist": "The Testers",
            "format": "lrc", "lyrics": "[00:01.00]One two", "hidden": false,
            "matchedBy": "song_artist",
            "submitter": {"keyId": "ab12", "displayName": "Ann <b>"},
        });
        let read = |row: &Value| from_unison(row, &song(), Some("W/\"7\"".into()));
        let found = read(&row).unwrap();
        assert_eq!(
            (found.remote_id.as_str(), found.timing),
            ("7", Timing::Line)
        );
        assert_eq!(found.credit_name.as_deref(), Some("Ann <b>"));
        assert_eq!(
            found.song_url.as_deref(),
            Some("https://unison.betterlyrics.org/song/a-B_9")
        );
        for (key, value) in [
            ("submitter", json!(null)),
            ("submitter", json!({"keyId": "../x", "displayName": "Ann"})),
            ("videoId", json!("a/b")),
            ("hidden", json!(true)),
            ("format", json!("html")),
            ("song", json!("Another")),
            ("artist", json!("Another")),
            ("lyrics", json!("[09:00.00]Late")),
        ] {
            assert!(
                read(&with(row.clone(), key, value.clone())).is_none(),
                "{key} {value}"
            );
        }
        // The code of the recording says more than its names.
        let named = with(row.clone(), "song", json!("Do Not Wait"));
        assert!(read(&with(named, "matchedBy", json!("isrc"))).is_some());
    }

    #[test]
    fn codes_of_recordings() {
        assert_eq!(isrc("gb-um7-10-29604").as_deref(), Some("GBUM71029604"));
        for bad in [
            "",
            "GBUM7102960",
            "GBUM710296O4",
            "1BUM71029604",
            "GBUM71029604;X",
        ] {
            assert_eq!(isrc(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_answer_belongs_to_the_song_as_it_was() {
        let before = song().asked_for();
        assert_eq!(before, "the testers\ndon't wait\nfirst\n200\nZZAAA2400001");
        let longer = Song {
            duration_ms: 203_000,
            ..song()
        };
        assert_ne!(longer.asked_for(), before);
    }

    #[test]
    fn plain_text_keeps_its_brackets_without_times() {
        let found = lines("plain", "[00:01.00]One").unwrap();
        assert_eq!((found[0].at_ms, found[0].text.as_str()), (None, "One"));
        assert_eq!(Timing::of(&found), Timing::Plain);
        assert!(Timing::Word < Timing::Line && Timing::Line < Timing::Plain);
    }
}
