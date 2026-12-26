pub(super) mod discovery;
pub(super) mod downloads;
pub(super) mod item;
mod mkv;
pub(in crate::http) mod opensubtitles;
mod signs;
pub(super) mod styled;

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::http::StatusCode;
use futures_util::FutureExt;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use tokio::{io::AsyncReadExt, sync::Semaphore};
use uuid::Uuid;

use super::{
    Result, bad, files, hidden,
    plan::{self, Action, ExternalSubtitle, Plan, Profile},
    render,
};
use crate::{
    http::ApiError,
    library::volume::{self, MediaInput},
};

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PlaybackChoices")]
pub(super) struct Choices {
    pub(super) audio_tracks: Vec<Track>,
    pub(super) subtitle_tracks: Vec<Track>,
    pub(super) languages: Languages,
    pub(super) summary: Summary,
}

impl Choices {
    pub(super) fn selected(&self) -> (Option<i32>, Option<i32>) {
        let selected = |tracks: &[Track]| tracks.iter().find(|t| t.selected).map(|t| t.id);
        (
            selected(&self.audio_tracks),
            selected(&self.subtitle_tracks),
        )
    }
}

impl Choices {
    /// The language settings that a switch asks to keep: only what differs from
    /// the tracks that were playing. `asked` uses -1 for subtitles off.
    pub(super) fn picked(
        &self,
        before: (Option<i32>, Option<i32>),
        asked: (Option<i32>, Option<i32>),
    ) -> Vec<(&'static str, String)> {
        // Deleting the download that was showing is not a wish for no subtitles.
        let deleted = before.1.is_some_and(|id| {
            downloads::gone(id) && !self.subtitle_tracks.iter().any(|t| t.id == id)
        });
        let commentary = |t: &Track| Some(t.id) == before.0 && t.commentary;
        self.wish(
            asked.0.is_some() && asked.0 != before.0,
            asked.1.is_some_and(|id| id != before.1.unwrap_or(-1)) && !deleted,
            self.audio_tracks.iter().any(commentary),
        )
    }

    /// The settings that keep the selected tracks: of the audio, the subtitle,
    /// or both. `left_commentary` says that a commentary would have played.
    pub(super) fn wish(
        &self,
        audio: bool,
        subtitles: bool,
        left_commentary: bool,
    ) -> Vec<(&'static str, String)> {
        let mut picked = Vec::new();
        if audio
            && let Some(track) = self.audio_tracks.iter().find(|t| t.selected)
            // A commentary is for one viewing, not for every later episode.
            && !track.commentary
        {
            if track.language != "und" {
                picked.push(("audio_language", track.language.clone()));
                if let Some(channels) = track.channels {
                    picked.push(("audio_channels", channels.to_string()));
                }
                picked.push(("audio_codec", track.codec.clone()));
            }
            if left_commentary {
                picked.push(("audio_commentary", "false".to_owned()));
            }
        }
        if subtitles {
            let chosen = self.subtitle_tracks.iter().find(|t| t.selected);
            let value = match chosen {
                None => Some("off".to_owned()),
                Some(track) if track.language != "und" => Some(track.language.clone()),
                Some(track) => track.forced.then(|| "forced".to_owned()),
            };
            if let Some(value) = value {
                picked.push(("subtitles", value));
                if let Some(track) = chosen {
                    picked.push(("subtitles_kind", track.kind().to_owned()));
                }
                // A picked subtitle also shows when the audio has its language.
                picked.push(("subtitles_foreign_only", "false".to_owned()));
            }
        }
        picked
    }
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PlaybackTrack")]
pub(super) struct Track {
    pub(super) id: i32,
    language: String,
    label: String,
    codec: String,
    default: bool,
    /// Flagged as forced, or its title says that it holds only signs, songs
    /// or foreign parts.
    forced: bool,
    /// Its title or flags say that it is a commentary.
    commentary: bool,
    /// A subtitle for the hard of hearing, by its title or flags.
    hearing_impaired: bool,
    /// The number of channels of an audio track, when the file names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<u32>,
    external: bool,
    selected: bool,
    /// Present for a subtitle that was downloaded from a provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    downloaded: Option<downloads::Downloaded>,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PlaybackLanguages")]
pub(super) struct Languages {
    pub(super) audio: Vec<Language>,
    pub(super) subtitles: Vec<Language>,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PlaybackLanguage")]
pub(super) struct Language {
    pub(super) code: String,
    label: String,
}

#[derive(Clone, Default, Serialize, JsonSchema)]
#[schemars(rename = "PlaybackSummary")]
pub(super) struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    video: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio: Option<String>,
    /// How many channels the sound has.
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hdr: Option<String>,
}

// Canonical ISO 639-2 codes. Libraries also use ISO 639-1, regional tags,
// bibliographic codes, and the display labels saved by older clients.
const LANGUAGES: &[(&str, &str, &str)] = &[
    ("ara", "ar", "Arabic"),
    ("ben", "bn", "Bengali"),
    ("bul", "bg", "Bulgarian"),
    ("cat", "ca", "Catalan"),
    ("zho", "zh", "Chinese"),
    ("hrv", "hr", "Croatian"),
    ("ces", "cs", "Czech"),
    ("dan", "da", "Danish"),
    ("nld", "nl", "Dutch"),
    ("eng", "en", "English"),
    ("est", "et", "Estonian"),
    ("fin", "fi", "Finnish"),
    ("fra", "fr", "French"),
    ("deu", "de", "German"),
    ("ell", "el", "Greek"),
    ("heb", "he", "Hebrew"),
    ("hin", "hi", "Hindi"),
    ("hun", "hu", "Hungarian"),
    ("isl", "is", "Icelandic"),
    ("ind", "id", "Indonesian"),
    ("ita", "it", "Italian"),
    ("jpn", "ja", "Japanese"),
    ("kor", "ko", "Korean"),
    ("lav", "lv", "Latvian"),
    ("lit", "lt", "Lithuanian"),
    ("msa", "ms", "Malay"),
    ("nor", "no", "Norwegian"),
    ("nob", "nb", "Norwegian Bokmål"),
    ("nno", "nn", "Norwegian Nynorsk"),
    ("fas", "fa", "Persian"),
    ("pol", "pl", "Polish"),
    ("por", "pt", "Portuguese"),
    ("ron", "ro", "Romanian"),
    ("rus", "ru", "Russian"),
    ("srp", "sr", "Serbian"),
    ("slk", "sk", "Slovak"),
    ("slv", "sl", "Slovenian"),
    ("spa", "es", "Spanish"),
    ("swe", "sv", "Swedish"),
    ("tam", "ta", "Tamil"),
    ("tel", "te", "Telugu"),
    ("tha", "th", "Thai"),
    ("tur", "tr", "Turkish"),
    ("ukr", "uk", "Ukrainian"),
    ("urd", "ur", "Urdu"),
    ("vie", "vi", "Vietnamese"),
    ("cym", "cy", "Welsh"),
];

fn normalize(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase();
    let code = value.split(['-', '_']).next().unwrap_or_default();
    let code = match code {
        "chi" => "zho",
        "cze" => "ces",
        "dut" => "nld",
        "fre" => "fra",
        "ger" => "deu",
        "gre" => "ell",
        "ice" => "isl",
        "may" => "msa",
        "per" => "fas",
        "rum" => "ron",
        "slo" => "slk",
        "wel" => "cym",
        code => code,
    };
    LANGUAGES
        .iter()
        .find(|(canonical, short, name)| {
            code == *canonical || code == *short || value.eq_ignore_ascii_case(name)
        })
        .map_or_else(
            || {
                if code.len() == 3 && code.bytes().all(|b| b.is_ascii_lowercase()) {
                    code
                } else {
                    "und"
                }
            },
            |(code, _, _)| *code,
        )
        .to_owned()
}

fn label(code: &str) -> &str {
    match code {
        "original" => "Original",
        "off" => "Off",
        "forced" => "Forced",
        "und" => "Unknown",
        code => LANGUAGES
            .iter()
            .find(|(value, _, _)| *value == code)
            .map_or(code, |(_, _, name)| *name),
    }
}

fn language(code: &str) -> Language {
    Language {
        code: code.into(),
        label: label(code).into(),
    }
}

pub(super) fn languages() -> Languages {
    Languages {
        audio: std::iter::once(language("original"))
            .chain(LANGUAGES.iter().map(|(code, _, _)| language(code)))
            .collect(),
        subtitles: ["off", "forced"]
            .into_iter()
            .map(language)
            .chain(LANGUAGES.iter().map(|(code, _, _)| language(code)))
            .collect(),
    }
}

fn available(tracks: &[Track], modes: &[&str]) -> Vec<Language> {
    let codes = tracks
        .iter()
        .map(|t| t.language.as_str())
        .filter(|&code| code != "und")
        .collect::<BTreeSet<_>>();
    let mut available: Vec<_> = codes.into_iter().map(language).collect();
    available.sort_unstable_by(|a, b| a.label.cmp(&b.label));
    modes
        .iter()
        .map(|code| language(code))
        .chain(available)
        .collect()
}

fn clean_tag(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn tag<'a>(stream: &'a Value, key: &str) -> Option<&'a str> {
    stream["tags"]
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))?
        .1
        .as_str()
}

impl Track {
    fn embedded(stream: &Value, kind: &str) -> Option<Self> {
        if stream["codec_type"] != kind || stream["disposition"]["attached_pic"] == 1 {
            return None;
        }
        let id = i32::try_from(stream["index"].as_u64()?).ok()?;
        let codec = stream["codec_name"]
            .as_str()
            .map_or_else(String::new, clean_tag);
        let language = normalize(tag(stream, "language").unwrap_or(""));
        let title = tag(stream, "title").map(clean_tag).unwrap_or_default();
        let flagged = stream["disposition"]["forced"] == 1;
        // A title is better evidence than the flag, which releases often leave
        // off a signs track and sometimes set on a full one.
        let forced = match signs::coverage(&title) {
            Some(coverage) if kind == "subtitle" => coverage == signs::Coverage::Partial,
            _ => flagged,
        };
        let commentary = stream["disposition"]["comment"] == 1
            || title.to_lowercase().contains("commentary")
            || title.contains("コメンタリー");
        let hearing_impaired = kind == "subtitle"
            && (stream["disposition"]["hearing_impaired"] == 1 || says_hearing_impaired(&title));
        let channels = stream["channels"]
            .as_u64()
            .filter(|n| kind == "audio" && *n > 0)
            .and_then(|n| u32::try_from(n).ok());
        let name = if language == "und" {
            format!(
                "{} {}",
                if kind == "audio" {
                    "Audio"
                } else {
                    "Subtitles"
                },
                i64::from(id) + 1
            )
        } else {
            label(&language).to_owned()
        };
        let label = if !title.is_empty() {
            title
        } else if forced && kind == "subtitle" {
            format!("{name} · Forced")
        } else {
            name
        };
        Some(Self {
            id,
            language,
            label,
            codec,
            forced,
            commentary,
            hearing_impaired,
            channels,
            default: stream["disposition"]["default"] == 1,
            external: false,
            selected: false,
            downloaded: None,
        })
    }
}

/// "SDH", "CC" or "hearing impaired" in a title or a file name, as a word.
fn says_hearing_impaired(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("hearing")
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "sdh" || word == "cc")
}

impl Track {
    /// The kind of a subtitle, as it is kept.
    fn kind(&self) -> &'static str {
        if self.forced {
            "forced"
        } else if self.hearing_impaired {
            "sdh"
        } else {
            "full"
        }
    }
}

#[derive(sqlx::FromRow)]
struct ScannedSubtitle {
    id: Uuid,
    revision: String,
    path: String,
    language: Option<String>,
    forced: bool,
}

impl ScannedSubtitle {
    fn track(&self) -> Option<Track> {
        let codec = sidecar_codec(&self.path)?;
        let language = normalize(self.language.as_deref().unwrap_or_default());
        let name = if language == "und" {
            "External subtitles"
        } else {
            label(&language)
        };
        let label = if self.forced {
            format!("{name} · Forced")
        } else {
            name.into()
        };
        // Negative IDs below Off are reserved for external tracks. The UUID
        // keeps a track choice stable across listings and unrelated rescans.
        let id = external_track_id(self.id);
        Some(Track {
            id,
            language,
            label,
            codec: codec.into(),
            default: false,
            forced: self.forced,
            commentary: false,
            hearing_impaired: says_hearing_impaired(&self.path),
            channels: None,
            external: true,
            selected: false,
            downloaded: None,
        })
    }
}

fn external_track_id(id: Uuid) -> i32 {
    -2 - (id.as_u128() % i32::MAX as u128) as i32
}

fn sidecar_codec(path: &str) -> Option<&'static str> {
    match Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "srt" => Some("subrip"),
        "vtt" => Some("webvtt"),
        "ass" | "ssa" => Some("ass"),
        _ => None,
    }
}

// Both the list and the reader require the association recorded by inventory,
// a live subtitle row in the same library, and the account's current grant.
const SIDECAR_FROM: &str = "
    FROM library_files media
    JOIN library_paths root ON root.id=media.library_path_id
    JOIN libraries l ON l.id=root.library_id
    JOIN library_access a ON a.library_id=l.id
    JOIN accounts u ON u.id=a.account_id
    JOIN file_streams c ON c.file_id=media.id AND c.source='sidecar' AND c.kind='subtitle'
    JOIN library_files s ON s.library_path_id=media.library_path_id AND s.path=c.external_path
    WHERE media.id=$1 AND a.account_id=$2 AND NOT u.disabled AND l.removed_at IS NULL
        AND (u.max_age IS NULL OR age_allows_file(u.id,media.id))
        AND media.status='ok' AND media.class IN ('primary','extra')
        AND s.class='sidecar' AND s.status='ok'";

async fn scanned_subtitles(
    pool: &PgPool,
    file: Uuid,
    account: Uuid,
) -> Result<Vec<ScannedSubtitle>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT c.id,s.content_stamp AS revision,s.path,c.language,c.is_forced AS forced
         {SIDECAR_FROM} AND s.size_bytes BETWEEN 1 AND $3 ORDER BY s.path,c.id",
    )))
    .bind(file)
    .bind(account)
    .bind(render::MAX_SIDECAR as i64)
    .fetch_all(pool)
    .await?)
}

fn find_id(tracks: &[Track], id: i32) -> Result<&Track> {
    let mut matches = tracks.iter().filter(|track| track.id == id);
    let first = matches.next().ok_or_else(|| bad("invalid_stream"))?;
    if matches.next().is_some() {
        return Err(bad("invalid_stream"));
    }
    Ok(first)
}

fn preferred_audio<'a>(
    tracks: &'a [Track],
    streams: &[Value],
    preferred: &str,
    commentary: bool,
    channels: Option<u32>,
    codec: Option<&str>,
) -> Option<&'a Track> {
    // A commentary plays only when the viewer asked for it, or nothing else is there.
    let of_kind = |wanted: bool| tracks.iter().filter(move |t| t.commentary == wanted);
    let kind = if of_kind(commentary).next().is_some() {
        commentary
    } else {
        !commentary
    };
    let tracks: Vec<&Track> = of_kind(kind).collect();
    let code = normalize(preferred);
    if code != "und"
        && let Some(&track) = tracks
            .iter()
            .filter(|track| track.language == code)
            // Of one language: as many channels and the codec that were
            // chosen before, then the one that the file marks.
            .min_by_key(|track| {
                (
                    channels.is_some_and(|n| track.channels != Some(n)),
                    codec.is_some_and(|codec| track.codec != codec),
                    !track.default,
                )
            })
    {
        return Some(track);
    }
    if preferred.eq_ignore_ascii_case("original")
        && let Some(original) = streams.iter().find(|stream| {
            stream["codec_type"] == "audio" && stream["disposition"]["original"] == 1
        })
        && let Some(&track) = tracks.iter().find(|track| original["index"] == track.id)
    {
        return Some(track);
    }
    tracks.into_iter().min_by_key(|track| !track.default)
}

#[derive(Default)]
struct SubtitleWish<'a> {
    language: Option<&'a str>,
    foreign_only: bool,
    format: Option<&'a str>,
    kind: Option<&'a str>,
}
impl<'a> From<&'a super::languages::Wanted> for SubtitleWish<'a> {
    fn from(wanted: &'a super::languages::Wanted) -> Self {
        Self {
            language: wanted.subtitles(),
            foreign_only: wanted.foreign_only(),
            format: wanted.format(),
            kind: wanted.kind(),
        }
    }
}
impl SubtitleWish<'_> {
    /// Where this codec stands in the preferred kinds. Lower is better, and
    /// kinds that the account did not name come last.
    fn rank(&self, codec: &str) -> usize {
        let order = match self.format {
            None | Some("any") => return 0,
            Some(order) => order,
        };
        let styled = matches!(codec, "ass" | "ssa");
        order
            .split(',')
            .position(|kind| match kind {
                "styled" => styled,
                "text" => plan::text_subtitle(codec) && !styled,
                "image" => plan::bitmap_subtitle(codec),
                _ => false,
            })
            .unwrap_or(usize::MAX)
    }
}

fn preferred_subtitle<'a>(
    tracks: &'a [Track],
    profile: &Profile,
    wish: &SubtitleWish<'_>,
    audio: Option<&Track>,
    has_video: bool,
) -> Option<&'a Track> {
    let preference = wish
        .language
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if preference.is_some_and(|value| value.eq_ignore_ascii_case("off")) {
        return None;
    }
    // Commentary text belongs to commentary audio.
    let commented = audio.is_some_and(|audio| audio.commentary);
    let playable = tracks.iter().filter(|track| {
        (commented || !track.commentary)
            && (track.external
                || plan::text_subtitle(&track.codec)
                || (has_video && plan::bitmap_subtitle(&track.codec))
                || profile.renders_subtitle(&track.codec))
    });
    let forced = preference.map_or(profile.forced_subtitles, |value| {
        value.eq_ignore_ascii_case("forced")
    });
    if forced {
        return playable.filter(|track| track.forced).min_by_key(|track| {
            (
                track.commentary != commented,
                !audio.is_some_and(|audio| {
                    audio.language != "und" && audio.language == track.language
                }),
                wish.rank(&track.codec),
                !track.default,
                track.external,
            )
        });
    }
    let code = normalize(preference?);
    if code == "und" {
        return None;
    }
    // The viewer understands this audio, so only its foreign parts need text.
    let understood = wish.foreign_only && audio.is_some_and(|audio| audio.language == code);
    // Who chose the signs or forced text does not want every line when a file
    // has none.
    let forced_only = understood || wish.kind == Some("forced");
    playable
        .filter(|track| track.language == code && (!forced_only || track.forced))
        .min_by_key(|track| {
            (
                track.commentary != commented,
                wish.kind.is_some_and(|kind| track.kind() != kind),
                track.forced,
                wish.rank(&track.codec),
                !track.default,
                track.external,
            )
        })
}

// Prefer the same named track or an unambiguous language match on the next disc.
pub(super) fn corresponding(old: &Value, next: &Value, kind: &str, id: Option<i32>) -> Option<i32> {
    let id = id.filter(|n| *n >= 0)?;
    let original = old["streams"]
        .as_array()?
        .iter()
        .filter_map(|s| Track::embedded(s, kind))
        .find(|t| t.id == id)?;
    let mut matches = next["streams"]
        .as_array()?
        .iter()
        .filter_map(|s| Track::embedded(s, kind))
        .filter(|t| t.language == original.language && t.forced == original.forced);
    let first = matches.next()?;
    if first.label == original.label {
        return Some(first.id);
    }
    let Some(second) = matches.next() else {
        return (original.language != "und").then_some(first.id);
    };
    std::iter::once(second)
        .chain(matches)
        .find(|t| t.label == original.label)
        .map(|t| t.id)
}

/// Every subtitle of one media file, and where the external ones come from.
struct Subtitles {
    tracks: Vec<Track>,
    external: Vec<ScannedSubtitle>,
    cached: Vec<(Track, ExternalSubtitle)>,
}

/// Embedded tracks, then sidecars, then downloads.
async fn subtitles(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    streams: &[Value],
) -> Result<Subtitles> {
    let external = scanned_subtitles(pool, file, account).await?;
    let mut tracks = streams
        .iter()
        .filter_map(|s| Track::embedded(s, "subtitle"))
        .collect::<Vec<_>>();
    tracks.extend(external.iter().filter_map(ScannedSubtitle::track));
    // Downloads follow the sidecars, so a sidecar wins between equal choices.
    let cached = downloads::listing(pool, account, file).await?;
    for (track, _) in &cached {
        if !tracks.iter().any(|t| t.id == track.id) {
            tracks.push(track.clone());
        }
    }
    Ok(Subtitles {
        tracks,
        external,
        cached,
    })
}

pub(super) async fn choose(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    probe: &Value,
    profile: &mut Profile,
    audio_track: Option<i32>,
    subtitle_track: Option<i32>,
) -> Result<Choices> {
    let wanted = super::languages::wanted(pool, account, file).await?;
    let streams = probe["streams"]
        .as_array()
        .ok_or_else(|| bad("not_playable"))?;
    let mut audio_tracks = streams
        .iter()
        .filter_map(|s| Track::embedded(s, "audio"))
        .collect::<Vec<_>>();
    let Subtitles {
        tracks: mut subtitle_tracks,
        external,
        cached,
    } = subtitles(pool, account, file, streams).await?;
    let audio = match audio_track {
        Some(id) => Some(find_id(&audio_tracks, id)?),
        None if profile.audio_stream.is_some() => {
            let id = profile
                .audio_stream
                .and_then(|id| i32::try_from(id).ok())
                .ok_or_else(|| bad("invalid_stream"))?;
            Some(find_id(&audio_tracks, id)?)
        }
        None => preferred_audio(
            &audio_tracks,
            streams,
            wanted.audio().unwrap_or("Original"),
            wanted.commentary(),
            wanted.channels(),
            wanted.codec(),
        ),
    };
    let video = plan::select(streams, "video", None).map_err(bad)?;
    let subtitle = match subtitle_track {
        Some(-1) => None,
        Some(id) if downloads::gone(id) && !subtitle_tracks.iter().any(|t| t.id == id) => None,
        Some(id) => Some(find_id(&subtitle_tracks, id)?),
        None if profile.subtitle_stream.is_some() => {
            let id = profile
                .subtitle_stream
                .and_then(|id| i32::try_from(id).ok())
                .ok_or_else(|| bad("invalid_stream"))?;
            Some(find_id(&subtitle_tracks, id)?)
        }
        None => preferred_subtitle(
            &subtitle_tracks,
            profile,
            &SubtitleWish::from(&wanted),
            audio,
            video.is_some(),
        ),
    };

    let audio_id = audio.map(|track| track.id);
    let subtitle_id = subtitle.map(|track| track.id);
    let summary = Summary::of(
        video,
        audio_id.and_then(|id| streams.iter().find(|s| s["index"] == id)),
    );
    profile.audio_stream = audio_id.and_then(|id| u32::try_from(id).ok());
    profile.subtitle_stream = subtitle_id.and_then(|id| u32::try_from(id).ok());
    profile.external_subtitle = subtitle.filter(|track| track.external).and_then(|track| {
        external
            .iter()
            .find(|row| {
                row.track()
                    .is_some_and(|candidate| candidate.id == track.id)
            })
            .map(|row| ExternalSubtitle {
                file_id: row.id,
                revision: row.revision.clone(),
            })
            .or_else(|| {
                cached
                    .iter()
                    .find(|(t, _)| t.id == track.id)
                    .map(|(_, selection)| selection.clone())
            })
    });
    // The chosen subtitle, including Off, is final for this working profile.
    profile.forced_subtitles = false;
    profile.intent_tracks = true;
    for track in &mut audio_tracks {
        track.selected = Some(track.id) == audio_id;
    }
    for track in &mut subtitle_tracks {
        track.selected = Some(track.id) == subtitle_id;
    }

    Ok(Choices {
        languages: Languages {
            audio: available(&audio_tracks, &["original"]),
            subtitles: available(&subtitle_tracks, &["off", "forced"]),
        },
        audio_tracks,
        subtitle_tracks,
        summary,
    })
}

impl Summary {
    fn of(video: Option<&Value>, audio: Option<&Value>) -> Self {
        let hdr = video
            .and_then(|video| {
                let side_data = video["side_data_list"].as_array().into_iter().flatten();
                if crate::library::probe::dolby_vision(video).is_some() {
                    return Some("Dolby Vision");
                }
                match video["color_transfer"].as_str()? {
                    "arib-std-b67" => Some("HLG"),
                    "smpte2084"
                        if side_data.clone().any(|s| {
                            s["side_data_type"]
                                .as_str()
                                .is_some_and(|kind| kind.contains("HDR10+"))
                        }) =>
                    {
                        Some("HDR10+")
                    }
                    "smpte2084" => Some("HDR10"),
                    _ => None,
                }
            })
            .map(str::to_owned);
        let video = video.and_then(|video| {
            let (_, height) = plan::display_size(video);
            let name = codec_label(video["codec_name"].as_str()?);
            Some(if height == 0 {
                name
            } else {
                format!("{height}p · {name}")
            })
        });
        let channels = audio
            .and_then(|audio| audio["channels"].as_u64())
            .filter(|channels| *channels > 0);
        let audio = audio.and_then(|audio| {
            let codec = codec_label(audio["codec_name"].as_str()?);
            let channels = match audio["channels"].as_u64() {
                Some(1) => "Mono".into(),
                Some(2) => "Stereo".into(),
                Some(6) => "5.1".into(),
                Some(8) => "7.1".into(),
                Some(channels) if channels > 0 => format!("{channels} channels"),
                _ => return Some(codec),
            };
            Some(format!("{codec} · {channels}"))
        });
        Self {
            video,
            audio,
            channels,
            hdr,
        }
    }
}

fn codec_label(codec: &str) -> String {
    match codec {
        "h264" => "H.264".into(),
        "ac3" => "Dolby Digital".into(),
        "eac3" => "Dolby Digital Plus".into(),
        "truehd" => "Dolby TrueHD".into(),
        codec => clean_tag(codec).to_ascii_uppercase(),
    }
}

pub(super) fn needs_vtt(plan: &Plan) -> bool {
    !plan.burn_subtitle
        && (plan.subtitle_vtt || (plan.action != Action::Direct && plan.subtitle.is_some()))
}

#[derive(sqlx::FromRow)]
struct DeliverySubtitle {
    #[sqlx(flatten)]
    file: files::LocalFile,
    revision: String,
}

async fn checked_sidecar(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    selection: &ExternalSubtitle,
) -> Result<DeliverySubtitle> {
    let row: DeliverySubtitle = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.library_path_id,s.path,s.content_stamp AS stamp,s.container,s.content_stamp AS revision
         {SIDECAR_FROM} AND c.id=$3",
    ))).bind(file).bind(account).bind(selection.file_id).fetch_one(pool).await?;
    if row.revision != selection.revision {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    Ok(row)
}

pub(super) async fn vtt(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    stamp: &str,
    plan: &Plan,
    input: MediaInput,
) -> Result<Vec<u8>> {
    if !needs_vtt(plan) {
        return Err(hidden());
    }
    if let Some(selection) = &plan.external_subtitle {
        return external(pool, account, file, selection, true).await;
    }
    let track = plan.subtitle.ok_or_else(hidden)?;
    let bytes = text(file, stamp, track, input).await?;
    Ok(bytes.to_vec())
}

/// A subtitle that is a file of its own, as WebVTT or as it is. A download is
/// always WebVTT.
async fn external(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    selection: &ExternalSubtitle,
    as_vtt: bool,
) -> Result<Vec<u8>> {
    static READERS: Semaphore = Semaphore::const_new(4);
    let _slot = READERS
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    if let Some(bytes) = downloads::delivery(pool, account, file, selection).await? {
        return Ok(bytes);
    }
    let row = checked_sidecar(pool, account, file, selection).await?;
    let codec = sidecar_codec(&row.file.path).ok_or_else(hidden)?;
    let reader = files::open(pool, &row.file).await?;
    let len = reader.size();
    if !(1..=render::MAX_SIDECAR).contains(&len) {
        return Err(bad("unsupported_subtitle"));
    }
    let mut bytes = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(15),
        reader.take(render::MAX_SIDECAR + 1).read_to_end(&mut bytes),
    )
    .await
    .map_err(ApiError::unavailable)?
    .map_err(ApiError::unavailable)?;
    if bytes.len() as u64 != len {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    if as_vtt {
        bytes = render::sidecar_subtitle(&bytes, codec)
            .await
            .map_err(ApiError::unavailable)?;
    }
    files::open(pool, &row.file).await?;
    checked_sidecar(pool, account, file, selection).await?;
    Ok(bytes)
}

type Reading = futures_util::future::BoxFuture<'static, Option<axum::body::Bytes>>;
type Readings = HashMap<(Uuid, String, u32), futures_util::future::WeakShared<Reading>>;

/// The one run for a track. It ends when nobody has it any more.
fn shared(
    readings: &Mutex<Readings>,
    key: (Uuid, String, u32),
    start: impl FnOnce() -> Reading,
) -> futures_util::future::Shared<Reading> {
    let mut readings = readings.lock().unwrap_or_else(|e| e.into_inner());
    readings.retain(|_, reading| reading.upgrade().is_some());
    if let Some(running) = readings.get(&key).and_then(|reading| reading.upgrade()) {
        return running;
    }
    let new = start().shared();
    if let Some(weak) = new.downgrade() {
        readings.insert(key, weak);
    }
    new
}

/// A text track inside a file, as WebVTT. The finished text stays on disk beside
/// the styled subtitles, because it can take minutes to read. The caller checks
/// that the file is still this version.
pub(super) async fn text(
    file: Uuid,
    stamp: &str,
    track: u32,
    input: MediaInput,
) -> Result<axum::body::Bytes> {
    if let Some(bytes) = styled::text(file, stamp, track).await {
        return Ok(bytes.into());
    }
    let bytes = inside(file, stamp, track, input).await?;
    // A track without lines is not kept.
    if bytes.windows(3).any(|part| part == b"-->") {
        styled::keep_text(file, stamp, track, bytes.to_vec()).await;
    }
    Ok(bytes)
}

/// A text track through the index of the file, when that has all lines. None
/// when FFmpeg has to read the file itself.
async fn indexed(
    input: &MediaInput,
    track: u32,
    options: &[&str],
    limit: u64,
) -> anyhow::Result<Option<Vec<u8>>> {
    match mkv::read(input, track, options, limit).await {
        Ok(text) => Ok(text.filter(|text| !text.is_empty())),
        // Nobody asks a storage twice that does not answer.
        Err(error)
            if matches!(
                error.downcast_ref::<volume::Error>(),
                Some(volume::Error::Unreachable(_))
            ) =>
        {
            Err(error)
        }
        Err(error) => {
            tracing::debug!(track, %error, "could not read a subtitle through the index");
            Ok(None)
        }
    }
}

async fn webvtt(input: &MediaInput, track: u32) -> anyhow::Result<Vec<u8>> {
    let text = indexed(input, track, &["-f", "webvtt"], render::MAX_VTT).await?;
    match text.filter(|text| text.starts_with(b"WEBVTT")) {
        Some(text) => Ok(text),
        None => render::subtitle(input, track).await,
    }
}

/// The text read from the file. FFmpeg reads the whole file for it,
/// which takes long over a network. Requests that come together share one run,
/// and it has places of its own, so that no player waits for it.
async fn inside(
    file: Uuid,
    stamp: &str,
    track: u32,
    input: MediaInput,
) -> Result<axum::body::Bytes> {
    static READINGS: LazyLock<Mutex<Readings>> = LazyLock::new(Mutex::default);
    static PLACES: Semaphore = Semaphore::const_new(2);
    let run = shared(&READINGS, (file, stamp.to_owned(), track), || {
        async move {
            let _place = PLACES.acquire().await.ok()?;
            match webvtt(&input, track).await {
                Ok(bytes) => Some(bytes.into()),
                Err(error) => {
                    tracing::warn!(%file, track, %error, "could not read a subtitle");
                    None
                }
            }
        }
        .boxed()
    });
    run.await
        .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "conversion_failed"))
}

/// The same for a player without a session of Heya's own. `track` is the
/// subtitle's row among the tracks of the file.
pub(super) async fn stored(
    pool: &PgPool,
    account: Uuid,
    file: Uuid,
    track: Uuid,
    as_vtt: bool,
) -> Result<Vec<u8>> {
    // The version that is there now. The reader checks that it stays so.
    let revision = sqlx::query_scalar(
        "SELECT coalesce(s.content_stamp,f.content_stamp) FROM file_streams c
         JOIN library_files f ON f.id=c.file_id
         LEFT JOIN library_files s ON c.source='sidecar' AND s.library_path_id=f.library_path_id
           AND s.path=c.external_path
         WHERE c.id=$1 AND c.file_id=$2 AND c.kind='subtitle' AND c.source<>'embedded'",
    )
    .bind(track)
    .bind(file)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    let selection = ExternalSubtitle {
        file_id: track,
        revision,
    };
    external(pool, account, file, &selection, as_vtt).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn requests_for_a_track_share_one_run_while_someone_waits() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        static STARTED: AtomicU32 = AtomicU32::new(0);
        static ENDED: AtomicU32 = AtomicU32::new(0);
        struct Run;
        impl Drop for Run {
            fn drop(&mut self) {
                ENDED.fetch_add(1, SeqCst);
            }
        }
        let readings = Mutex::default();
        let run = |track, waits: bool| {
            shared(&readings, (Uuid::nil(), "1".into(), track), || {
                STARTED.fetch_add(1, SeqCst);
                let run = Run;
                async move {
                    let _run = run;
                    if waits {
                        std::future::pending::<()>().await;
                    }
                    Some("text".into())
                }
                .boxed()
            })
        };
        let (one, two) = (run(1, false), run(1, false));
        assert_eq!(STARTED.load(SeqCst), 1);
        assert_eq!(
            (one.await, two.await.unwrap()),
            (Some("text".into()), "text".into())
        );
        let (one, two) = (run(2, true), run(2, true));
        assert_eq!((STARTED.load(SeqCst), ENDED.load(SeqCst)), (2, 1));
        drop(one);
        assert_eq!(ENDED.load(SeqCst), 1);
        drop(two);
        assert_eq!(ENDED.load(SeqCst), 2);
        drop(run(2, true));
        assert_eq!(STARTED.load(SeqCst), 3);
    }

    /// A film over a slow network takes longer than the usual 15 seconds.
    #[tokio::test]
    #[ignore = "takes 20 seconds"]
    async fn a_slow_file_gives_its_subtitle() {
        let folder = tempfile::tempdir().unwrap();
        let path = |name: &str| folder.path().join(name);
        std::fs::write(
            path("a.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nLast line\n",
        )
        .unwrap();
        let mut film = std::process::Command::new("ffmpeg");
        film.args(["-v", "error", "-f", "lavfi", "-i", "sine=d=60", "-i"])
            .arg(path("a.srt"))
            .args(["-map", "0", "-map", "1", "-c:a", "flac"])
            .arg(path("film.mkv"));
        assert!(film.status().unwrap().success());
        let pipe = path("slow.mkv");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let (film, target) = (std::fs::read(path("film.mkv")).unwrap(), pipe.clone());
        let writer = std::thread::spawn(move || {
            use std::io::Write;
            let mut target = std::fs::File::create(target).unwrap();
            for part in film.chunks(film.len().div_ceil(20)) {
                std::thread::sleep(Duration::from_secs(1));
                target.write_all(part).unwrap();
            }
        });
        let started = std::time::Instant::now();
        let bytes = inside(Uuid::nil(), "1", 1, MediaInput::Path(pipe)).await;
        assert!(started.elapsed() > Duration::from_secs(18));
        let text = String::from_utf8(bytes.ok().unwrap().to_vec()).unwrap();
        assert!(text.starts_with("WEBVTT") && text.contains("Last line"));
        writer.join().unwrap();
    }

    #[test]
    fn normalize_probe_codes_and_saved_labels() {
        for (raw, expected) in [
            (" English ", "eng"),
            ("en-US", "eng"),
            ("DA_dk", "dan"),
            ("ger", "deu"),
            ("FRE", "fra"),
            ("Japanese", "jpn"),
            ("", "und"),
        ] {
            assert_eq!(normalize(raw), expected, "{raw}");
        }
        let choices = languages();
        assert_eq!(choices.audio[0].code, "original");
        assert_eq!(choices.subtitles[0].code, "off");
        assert_eq!(choices.subtitles[1].code, "forced");
        assert!(
            choices
                .audio
                .iter()
                .any(|entry| entry.code == "dan" && entry.label == "Danish")
        );
    }

    #[test]
    fn a_chosen_kind_channels_and_codec_tell_one_language_apart() {
        let audio = |index, codec, channels| {
            json!({"codec_type":"audio","codec_name":codec,"index":index,"channels":channels,
                   "tags":{"language":"jpn"},"disposition":{"default":u8::from(index == 1)}})
        };
        let text = |index, title, forced| {
            json!({"codec_type":"subtitle","codec_name":"ass","index":index,
                   "tags":{"language":"eng","title":title},"disposition":{"forced":forced}})
        };
        let streams = [
            audio(1, "aac", 2),
            audio(2, "flac", 6),
            audio(3, "dts", 6),
            text(4, "Full", 0),
            text(5, "Signs & Songs", 0),
            text(6, "English SDH", 0),
        ];
        let tracks = |kind| -> Vec<Track> {
            streams
                .iter()
                .filter_map(|s| Track::embedded(s, kind))
                .collect()
        };
        let (audio, subtitles) = (tracks("audio"), tracks("subtitle"));
        for (channels, codec, id) in [
            (None, None, 1),
            (Some(6), None, 2),
            (Some(6), Some("dts"), 3),
            // Nothing fits: the usual rule.
            (Some(8), Some("opus"), 1),
        ] {
            let chosen = preferred_audio(&audio, &streams, "jpn", false, channels, codec);
            assert_eq!(chosen.unwrap().id, id, "{channels:?} {codec:?}");
        }
        let profile = Profile::default();
        for (kind, id) in [
            (None, 4),
            (Some("full"), 4),
            (Some("forced"), 5),
            (Some("sdh"), 6),
        ] {
            let wish = SubtitleWish {
                language: Some("eng"),
                kind,
                ..Default::default()
            };
            let chosen = preferred_subtitle(&subtitles, &profile, &wish, None, true);
            assert_eq!(chosen.unwrap().id, id, "{kind:?}");
        }
        // A file without signs shows nothing to who chose them.
        let wish = SubtitleWish {
            language: Some("eng"),
            kind: Some("forced"),
            ..Default::default()
        };
        assert!(preferred_subtitle(&subtitles[..1], &profile, &wish, None, true).is_none());
    }

    #[test]
    fn rank_language_matches_and_preserve_explicit_off() {
        let streams = json!([
            {"codec_type":"audio","codec_name":"aac","index":1,"tags":{"language":"eng"},
             "disposition":{"default":1}},
            {"codec_type":"audio","codec_name":"ac3","index":2,"tags":{"language":"da-DK","title":"Danish\n"}},
            {"codec_type":"subtitle","codec_name":"subrip","index":3,"tags":{"language":"eng"},
             "disposition":{"forced":1}},
            {"codec_type":"subtitle","codec_name":"ass","index":4,"tags":{"language":"dan"},
             "disposition":{"forced":1}},
            {"codec_type":"subtitle","codec_name":"subrip","index":5,"tags":{"language":"da"}},
            {"codec_type":"subtitle","codec_name":"subrip","index":6,"tags":{"language":"off"}},
        ]);
        let streams = streams.as_array().unwrap();
        let audio: Vec<_> = streams
            .iter()
            .filter_map(|s| Track::embedded(s, "audio"))
            .collect();
        let subtitles: Vec<_> = streams
            .iter()
            .filter_map(|s| Track::embedded(s, "subtitle"))
            .collect();
        let danish = preferred_audio(&audio, streams, "Danish", false, None, None).unwrap();
        assert_eq!((danish.id, danish.label.as_str()), (2, "Danish"));
        assert_eq!(
            preferred_audio(&audio, streams, "Japanese", false, None, None)
                .unwrap()
                .id,
            1
        );
        let profile: Profile = serde_json::from_value(json!({"forced_subtitles":true})).unwrap();
        let wish = |language| SubtitleWish {
            language: Some(language),
            ..Default::default()
        };
        assert_eq!(
            preferred_subtitle(&subtitles, &profile, &wish("Forced"), Some(danish), true)
                .unwrap()
                .id,
            4
        );
        assert_eq!(
            preferred_subtitle(&subtitles, &profile, &wish("Danish"), Some(danish), true)
                .unwrap()
                .id,
            5
        );
        assert!(
            preferred_subtitle(&subtitles, &profile, &wish("Off"), Some(danish), true).is_none()
        );
        // With Danish audio only the forced Danish track shows. English audio needs the full one.
        let foreign = SubtitleWish {
            foreign_only: true,
            ..wish("dan")
        };
        for (audio, id) in [(danish, 4), (&audio[0], 5)] {
            let chosen = preferred_subtitle(&subtitles, &profile, &foreign, Some(audio), true);
            assert_eq!(chosen.unwrap().id, id);
        }
        let mut several = subtitles.clone();
        several[1].forced = false;
        for (format, id) in [("styled", 4), ("text", 5), ("image", 4), ("any", 4)] {
            let wish = SubtitleWish {
                format: Some(format),
                ..wish("dan")
            };
            let chosen = preferred_subtitle(&several, &profile, &wish, Some(danish), true);
            assert_eq!(chosen.unwrap().id, id, "{format}");
        }
    }
}
