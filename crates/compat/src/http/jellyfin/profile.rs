//! What an app can play, from the description of itself that it sends.
//!
//! Heya's own planner decides. This only translates: whether the file fits as it
//! is, what of it can stay when it does not, and what the app wishes. An unknown
//! condition, or one about something that Heya does not know of the file, holds.
//! Else a film would be converted without need.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

use serde_json::Value;

use super::{
    media::{MediaSource, MediaStream},
    params::Params,
};
use crate::http::playback::{Abilities, AppPlayer};

const NOTED_NAMES: usize = 100;

/// A field of a JSON object, whose name can be in any case.
fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    let (_, found) = value
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
    (!found.is_null()).then_some(found)
}

fn text(value: &Value, name: &str) -> String {
    match field(value, name) {
        Some(Value::String(text)) => text.trim().to_ascii_lowercase(),
        Some(value @ (Value::Bool(_) | Value::Number(_))) => value.to_string(),
        _ => String::new(),
    }
}

fn rows<'a>(value: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    let rows = field(value, name).and_then(Value::as_array);
    rows.into_iter().flatten()
}

/// The names that an app uses for a container, by the one of FFprobe's family.
fn containers(source: &MediaSource) -> Vec<&str> {
    let own = source.container.as_deref().unwrap_or_default();
    let family: &[&str] = match own {
        "mp4" | "m4v" | "mov" => &["mp4", "m4v", "mov"],
        "mkv" => &["mkv", "matroska"],
        "ts" | "m2ts" | "mts" | "mpegts" => &["ts", "m2ts", "mts", "mpegts"],
        "mpg" | "mpeg" | "vob" => &["mpg", "mpeg", "vob"],
        "wmv" | "asf" => &["wmv", "asf"],
        _ => return vec![own],
    };
    family.to_vec()
}

fn codecs(own: &str) -> Vec<&str> {
    match own {
        "h264" => vec!["h264", "avc"],
        "hevc" => vec!["hevc", "h265"],
        "mpeg2video" => vec!["mpeg2video", "mpeg2"],
        "dts" => vec!["dts", "dca"],
        _ => vec![own],
    }
}

/// Whether a list with commas names one of these. An empty list names all, and
/// one that starts with a minus names all but those in it.
fn names(list: &str, any: &[&str]) -> bool {
    let (list, not) = match list.strip_prefix('-') {
        Some(rest) => (rest, true),
        None => (list, false),
    };
    let mut parts = list
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .peekable();
    parts.peek().is_none() || parts.any(|part| any.contains(&part)) != not
}

/// Whether a list names one of these itself. An empty list says nothing, and one
/// of exceptions says nothing about what it leaves out.
fn says(list: &str, any: &[&str]) -> bool {
    !list.is_empty() && !list.starts_with('-') && names(list, any)
}

/// Note a name that Heya does not know, once in the life of the server.
fn note_unknown(name: &str) {
    static SEEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let name: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(40)
        .collect();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < NOTED_NAMES && seen.insert(name.clone()) {
        tracing::info!(target: "heya::http::jellyfin::profile",
            name,
            "a Jellyfin app sent a condition that Heya does not know"
        );
    }
}

/// What Heya knows of the file, for the conditions of an app.
struct Facts<'a> {
    source: &'a MediaSource,
    video: Option<&'a MediaStream>,
    audio: Option<&'a MediaStream>,
    /// The app chose another track than the first.
    second_audio: bool,
    device: Abilities,
}

enum Fact {
    Text(String),
    Number(f64),
    Unknown,
}

impl Facts<'_> {
    fn of(&self, property: &str) -> Fact {
        let number = |value: Option<f64>| value.map_or(Fact::Unknown, Fact::Number);
        let whole = |value: Option<i64>| number(value.map(|value| value as f64));
        let text = |value: Option<&str>| {
            value.map_or(Fact::Unknown, |text| Fact::Text(text.to_ascii_lowercase()))
        };
        let count = |kind: &str| {
            let streams = self.source.media_streams.iter();
            Fact::Number(streams.filter(|s| s.kind == kind).count() as f64)
        };
        let yes = |value: Option<bool>| value.map_or(Fact::Unknown, |v| Fact::Text(v.to_string()));
        let (video, audio) = (self.video, self.audio);
        match property {
            "videoprofile" => text(video.and_then(|s| s.profile.as_deref())),
            "videolevel" => number(video.and_then(|s| s.level).filter(|level| *level > 0.0)),
            "width" => whole(video.and_then(|s| s.width)),
            "height" => whole(video.and_then(|s| s.height)),
            "videobitdepth" => whole(video.and_then(|s| s.bit_depth)),
            "videobitrate" => whole(video.and_then(|s| s.bit_rate).or(self.source.bitrate)),
            "videoframerate" => number(video.and_then(|s| s.average_frame_rate)),
            "videorangetype" => text(video.map(|s| s.video_range_type)),
            "isanamorphic" => yes(video.and_then(|s| s.is_anamorphic)),
            "isinterlaced" => yes(video.map(|s| s.is_interlaced)),
            "numvideostreams" => count("Video"),
            "numaudiostreams" => count("Audio"),
            "audioprofile" => text(audio.and_then(|s| s.profile.as_deref())),
            "audiochannels" => whole(audio.and_then(|s| s.channels)),
            "audiosamplerate" => whole(audio.and_then(|s| s.sample_rate)),
            "audiobitdepth" => whole(audio.and_then(|s| s.bit_depth)),
            "audiobitrate" => whole(audio.and_then(|s| s.bit_rate)),
            "issecondaryaudio" => yes(Some(self.second_audio)),
            // Known, and Heya does not store it.
            "refframes" | "videocodectag" | "packetlength" | "has64bitoffsets"
            | "videotimestamp" | "isavc" | "numstreams" => Fact::Unknown,
            other => {
                note_unknown(other);
                Fact::Unknown
            }
        }
    }

    /// Dolby Vision without a picture for other screens. An app that does not
    /// know it shows green and purple.
    fn only_dolby_vision(&self) -> bool {
        self.video
            .is_some_and(|video| video.video_range_type == "DOVI")
    }

    /// Whether an administrator says that the device takes what this is about.
    fn vouched(&self, property: &str) -> bool {
        let codec = self.video.and_then(|s| s.codec.as_deref()).unwrap_or("");
        match property {
            "videoprofile" | "videolevel" => self.device.video(codec) == Some(true),
            "videobitdepth" => self.device.ten_bit == Some(true),
            "videorangetype" => self.device.hdr == Some(true),
            "width" | "height" => self
                .device
                .max_height
                .zip(self.video.and_then(|s| s.height))
                .is_some_and(|(most, own)| own <= i64::from(most)),
            _ => false,
        }
    }

    fn holds(&self, condition: &Value) -> bool {
        let wanted = text(condition, "Value");
        let plain = |text: &str| text.replace([' ', '-', '_'], "");
        let any = |own: &str| wanted.split('|').any(|one| plain(one) == plain(own));
        let kind = text(condition, "Condition");
        let property = text(condition, "Property");
        if self.vouched(&property) {
            return true;
        }
        match (self.of(&property), kind.as_str()) {
            (Fact::Unknown, _) => true,
            (Fact::Text(own), "equals" | "equalsany") => any(&own),
            (Fact::Text(own), "notequals") => !any(&own),
            (Fact::Number(own), kind) => {
                let mut values = wanted
                    .split('|')
                    .filter_map(|one| one.trim().parse::<f64>().ok());
                match kind {
                    "equals" | "equalsany" => wanted.is_empty() || values.any(|one| one == own),
                    "notequals" => !values.any(|one| one == own),
                    "lessthanequal" => values.next().is_none_or(|most| own <= most),
                    "greaterthanequal" => values.next().is_none_or(|least| own >= least),
                    _ => true,
                }
            }
            (Fact::Text(_), _) => true,
        }
    }

    fn all_hold(&self, value: &Value, name: &str) -> bool {
        rows(value, name).all(|condition| self.holds(condition))
    }

    /// The parts of `CodecProfiles` that are about this codec.
    fn about<'b>(
        &'b self,
        profile: &'b Value,
        kind: &'b str,
        codec: &'b str,
    ) -> impl Iterator<Item = &'b Value> {
        self.of_codec(profile, kind, codec, containers(self.source))
    }

    /// The same for a codec that Heya makes, in a stream.
    fn about_made<'b>(
        &'b self,
        profile: &'b Value,
        kind: &'b str,
        codec: &'b str,
    ) -> impl Iterator<Item = &'b Value> {
        self.of_codec(profile, kind, codec, vec!["ts", "mpegts", "mp4", "hls"])
    }

    fn of_codec<'b>(
        &'b self,
        profile: &'b Value,
        kind: &'b str,
        codec: &'b str,
        containers: Vec<&'b str>,
    ) -> impl Iterator<Item = &'b Value> {
        rows(profile, "CodecProfiles").filter(move |one| {
            text(one, "Type") == kind
                && names(&text(one, "Codec"), &codecs(codec))
                && names(&text(one, "Container"), &containers)
                && self.all_hold(one, "ApplyConditions")
        })
    }
}

fn names_dolby_vision(profile: &Value) -> bool {
    rows(profile, "CodecProfiles")
        .flat_map(|one| rows(one, "Conditions"))
        .filter(|condition| text(condition, "Property") == "videorangetype")
        .filter(|condition| text(condition, "Condition").starts_with("equals"))
        .any(|condition| {
            text(condition, "Value")
                .split('|')
                .any(|one| one.trim() == "dovi")
        })
}

/// The lowest number that a condition of this name allows at most.
fn most<'a>(profiles: impl Iterator<Item = &'a Value>, property: &str) -> Option<u32> {
    profiles
        .flat_map(|one| rows(one, "Conditions"))
        .filter(|condition| {
            text(condition, "Property") == property
                && text(condition, "Condition") == "lessthanequal"
        })
        .filter_map(|condition| text(condition, "Value").parse().ok())
        .min()
}

fn lower(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    a.into_iter().chain(b).min()
}

/// The way an app gets a file: the file itself, or a stream that Heya makes.
/// The address of a stream says all of this again.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Wish {
    /// The app plays the file as it is.
    pub direct: bool,
    /// Only the picture's format keeps the app from the file: it did not say that
    /// it plays it. When Heya can make no stream, the file is still worth a try.
    pub unsure: bool,
    /// The app takes HLS, the only kind of stream that Heya makes for it.
    pub hls: bool,
    /// The app takes no stream now, so what its device cannot play is no reason
    /// to make one.
    files_only: bool,
    /// The picture can stay as it is in a stream.
    copy_video: bool,
    copy_audio: bool,
    /// The app takes segments of MP4, which a copy of HEVC needs.
    mp4: bool,
    hdr: bool,
    /// These four are for what Heya makes, not for what it copies.
    max_width: Option<u32>,
    max_height: Option<u32>,
    max_kbps: Option<u32>,
    max_channels: Option<u32>,
    /// Numbers of tracks as the app counts them.
    pub audio: Option<usize>,
    /// The bitmap subtitle that the app chose. A stream has it in the picture.
    pub burn: Option<usize>,
}

/// The number of a track that the app chose. Below zero is none.
fn chosen(params: &Params, name: &str) -> Option<usize> {
    params.get(name)?.parse().ok()
}

impl Wish {
    /// From the body or the address of a question before playing.
    pub(super) fn read(
        source: &MediaSource,
        said: &Params,
        profile: &Value,
        device: &Abilities,
    ) -> Self {
        let stream = |kind: &str| source.media_streams.iter().find(|s| s.kind == kind);
        let track = |kind: &str, index: Option<usize>| {
            let mut all = source.media_streams.iter().filter(|s| s.kind == kind);
            all.find(|s| Some(s.index) == index)
        };
        let audio = track("Audio", chosen(said, "audiostreamindex"));
        let first = track("Audio", source.default_audio_stream_index).or_else(|| stream("Audio"));
        let facts = Facts {
            source,
            video: stream("Video"),
            audio: audio.or(first),
            second_audio: audio
                .is_some_and(|audio| Some(audio.index) != stream("Audio").map(|s| s.index)),
            device: *device,
        };
        let own = |stream: Option<&MediaStream>| {
            let codec = stream.and_then(|s| s.codec.as_deref());
            codec.unwrap_or_default().to_owned()
        };
        let (video, sound) = (own(facts.video), own(facts.audio));
        let burn = track("Subtitle", chosen(said, "subtitlestreamindex"))
            .filter(|s| s.probed.is_some() && !s.is_text_subtitle_stream);

        let rate = said
            .get("maxstreamingbitrate")
            .map(str::to_owned)
            .unwrap_or_else(|| text(profile, "MaxStreamingBitrate"));
        // Heya converts the picture for any limit in a request, so one that the
        // file keeps is not passed on.
        let max_kbps = rate
            .parse::<f64>()
            .ok()
            .filter(|bits| *bits > 0.0)
            .filter(|bits| source.bitrate.is_some_and(|own| own as f64 > *bits))
            .map(|bits| (bits / 1000.0) as u32);

        let seen_there = device.video(&video) == Some(true);
        let heard_there = device.sound(&sound) == Some(true);
        let container = containers(source);
        let mut seen = facts.about(profile, "video", &video);
        let picture_fits = seen.all(|one| facts.all_hold(one, "Conditions"))
            && (profile.is_null()
                || !facts.only_dolby_vision()
                || names_dolby_vision(profile)
                || device.hdr == Some(true));
        let mut heard = facts.about(profile, "videoaudio", &sound);
        let sound_fits = heard.all(|one| facts.all_hold(one, "Conditions"));
        let listed = field(profile, "DirectPlayProfiles").is_none()
            || rows(profile, "DirectPlayProfiles").any(|one| {
                text(one, "Type") == "video"
                    && names(&text(one, "Container"), &container)
                    && (seen_there || names(&text(one, "VideoCodec"), &codecs(&video)))
                    && (sound.is_empty()
                        || heard_there
                        || names(&text(one, "AudioCodec"), &codecs(&sound)))
            });
        // Many devices play AV1 without a decoder of their own, and it stutters.
        // Their apps say that they play everything. So an app has to name it.
        let named = video != "av1"
            || seen_there
            || rows(profile, "DirectPlayProfiles").any(|one| {
                text(one, "Type") == "video"
                    && names(&text(one, "Container"), &container)
                    && says(&text(one, "VideoCodec"), &["av1"])
            });
        let mut boxes = rows(profile, "ContainerProfiles").filter(|one| {
            text(one, "Type") == "video" && names(&text(one, "Container"), &container)
        });
        let fits = said.flag("enabledirectplay") != Some(false)
            && listed
            && boxes.all(|one| facts.all_hold(one, "Conditions"))
            && picture_fits
            && sound_fits
            && max_kbps.is_none()
            && burn.is_none_or(|subtitle| embeds(profile, subtitle));

        // The stream that the app takes. Nearly all take H.264 with AAC in HLS.
        let hls = rows(profile, "TranscodingProfiles")
            .find(|one| text(one, "Type") == "video" && text(one, "Protocol") == "hls");
        let takes = |name: &str, codec: &str| {
            hls.is_some_and(|one| {
                let list = text(one, name);
                !list.is_empty()
                    && names(&list, &codecs(codec))
                    && (codec != "av1" || says(&list, &["av1"]))
            })
        };
        let mp4 = hls.is_some_and(|one| names("mp4,fmp4,m4s", &[&text(one, "Container")]));
        let lowest = |kind, codec, property| {
            most(facts.about_made(profile, kind, codec).chain(hls), property)
        };
        // Copied sound has to fit as well as made sound.
        let most_channels = lower(
            hls.and_then(|one| text(one, "MaxAudioChannels").parse().ok()),
            said.get("maxaudiochannels").and_then(|n| n.parse().ok()),
        );
        let few_channels = most_channels
            .zip(facts.audio.and_then(|audio| audio.channels))
            .is_none_or(|(most, own)| own <= i64::from(most));
        let hls_taken = field(profile, "TranscodingProfiles").is_none() || hls.is_some();
        // An app that takes no stream gets the file, whatever it says about it.
        // Playing may fail then, and without the file it does for certain.
        let files_only = !hls_taken || said.flag("enabletranscoding") == Some(false);
        let only_files = said.flag("enabletranscoding") == Some(false)
            && said.flag("enabledirectplay") != Some(false);
        let direct = fits && (named || !hls_taken) || only_files;
        Self {
            direct,
            unsure: fits && !direct,
            hls: hls_taken,
            files_only,
            copy_video: said.flag("allowvideostreamcopy") != Some(false)
                && picture_fits
                && takes("VideoCodec", &video)
                && hls.is_some_and(|one| facts.all_hold(one, "Conditions")),
            copy_audio: said.flag("allowaudiostreamcopy") != Some(false)
                && sound_fits_in_a_stream(&facts, profile, &sound)
                && few_channels
                && takes("AudioCodec", &sound),
            mp4,
            hdr: facts
                .about(profile, "video", &video)
                .flat_map(|one| rows(one, "Conditions"))
                .filter(|condition| text(condition, "Property") == "videorangetype")
                .all(|condition| facts.holds(condition)),
            max_width: lowest("video", "h264", "width"),
            max_height: lowest("video", "h264", "height"),
            max_kbps,
            max_channels: lower(lowest("videoaudio", "aac", "audiochannels"), most_channels),
            audio: audio.map(|audio| audio.index),
            burn: burn.map(|subtitle| subtitle.index),
        }
    }

    /// From the address of a stream. Only a wish: the planner has the last word.
    pub(super) fn from_address(params: &Params) -> Self {
        let number = |name: &str| params.get(name)?.parse().ok();
        Self {
            direct: false,
            unsure: false,
            hls: true,
            files_only: false,
            copy_video: params.is("allowvideostreamcopy"),
            copy_audio: params.is("allowaudiostreamcopy"),
            mp4: params.get("segmentcontainer") == Some("mp4"),
            hdr: params.is("allowhdr"),
            max_width: number("maxwidth"),
            max_height: number("maxheight"),
            max_kbps: number("videobitrate").map(|bits: u32| bits / 1000),
            max_channels: number("maxaudiochannels"),
            audio: chosen(params, "audiostreamindex"),
            burn: chosen(params, "subtitlestreamindex"),
        }
    }

    /// The part of the address after `?` that says this.
    pub(super) fn address(&self) -> String {
        let number = |name: &str, value: Option<u32>| value.map(|n| format!("{name}={n}"));
        let track = |name: &str, value: Option<usize>| value.map(|n| format!("{name}={n}"));
        let parts = [
            Some(format!("AllowVideoStreamCopy={}", self.copy_video)),
            Some(format!("AllowAudioStreamCopy={}", self.copy_audio)),
            Some(format!(
                "SegmentContainer={}",
                if self.mp4 { "mp4" } else { "ts" }
            )),
            Some(format!("AllowHdr={}", self.hdr)),
            number("MaxWidth", self.max_width),
            number("MaxHeight", self.max_height),
            number(
                "VideoBitrate",
                self.max_kbps.map(|kbps| kbps.saturating_mul(1000)),
            ),
            number("MaxAudioChannels", self.max_channels),
            track("AudioStreamIndex", self.audio),
            track("SubtitleStreamIndex", self.burn),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join("&")
    }

    /// In the words of Heya's planner, for this file.
    pub(super) fn player(&self, source: &MediaSource, device: Abilities) -> AppPlayer {
        let track = |index: Option<usize>| {
            let index = index?;
            let mut all = source.media_streams.iter();
            all.find(|s| s.index == index)?.probed
        };
        AppPlayer {
            device: if self.files_only {
                Abilities::default()
            } else {
                device
            },
            direct: self.direct,
            copy_video: self.copy_video,
            copy_audio: self.copy_audio,
            mp4: self.mp4,
            hdr: self.hdr,
            max_width: self.max_width,
            max_height: self.max_height,
            max_kbps: self.max_kbps,
            max_channels: self.max_channels,
            audio: track(self.audio),
            // The file has the track itself.
            burn: track(self.burn.filter(|_| !self.direct)),
        }
    }
}

/// A stream has one audio track, so no second one.
fn sound_fits_in_a_stream(facts: &Facts<'_>, profile: &Value, codec: &str) -> bool {
    facts
        .about(profile, "videoaudio", codec)
        .flat_map(|one| rows(one, "Conditions"))
        .filter(|condition| text(condition, "Property") != "issecondaryaudio")
        .all(|condition| facts.holds(condition))
}

/// Whether the app shows this track from inside the file. It does when it says
/// nothing about subtitles at all.
fn embeds(profile: &Value, subtitle: &MediaStream) -> bool {
    let own = subtitle.codec.as_deref().unwrap_or_default();
    let family: &[&str] = match own {
        "hdmv_pgs_subtitle" => &["hdmv_pgs_subtitle", "pgssub", "pgs"],
        "dvd_subtitle" => &["dvd_subtitle", "dvdsub", "vobsub"],
        "dvb_subtitle" => &["dvb_subtitle", "dvbsub"],
        _ => &[],
    };
    field(profile, "SubtitleProfiles").is_none()
        || rows(profile, "SubtitleProfiles").any(|one| {
            let format = text(one, "Format");
            text(one, "Method") == "embed" && (format == own || family.contains(&format.as_str()))
        })
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)] // The other fields are private.
mod tests {
    use super::*;
    use serde_json::json;

    fn track(index: usize, kind: &'static str, codec: &str) -> MediaStream {
        let mut track = MediaStream::default();
        track.index = index;
        track.kind = kind;
        track.codec = Some(codec.into());
        track.probed = index.checked_sub(1).map(|n| n as u32);
        track
    }

    /// 4K HEVC in HDR10 with two audio tracks, a text and a bitmap subtitle.
    fn film() -> MediaSource {
        let mut text = track(0, "Subtitle", "subrip");
        text.is_text_subtitle_stream = true;
        let mut video = track(1, "Video", "hevc");
        video.profile = Some("Main 10".into());
        video.level = Some(150.0);
        (video.width, video.height) = (Some(3840), Some(2160));
        video.bit_depth = Some(10);
        video.video_range_type = "HDR10";
        let [mut first, mut second] = [track(2, "Audio", "eac3"), track(3, "Audio", "aac")];
        (first.channels, second.channels) = (Some(6), Some(6));
        let mut film = MediaSource::default();
        film.container = Some("mkv".into());
        film.bitrate = Some(40_000_000);
        let bitmap = track(4, "Subtitle", "hdmv_pgs_subtitle");
        film.media_streams = vec![text, video, first, second, bitmap];
        film
    }

    fn wish(query: &str, profile: Value) -> Wish {
        Wish::read(
            &film(),
            &Params::read(query),
            &profile,
            &Abilities::default(),
        )
    }

    /// An app that plays this film, but for what `change` says.
    fn able(change: Value) -> Value {
        let mut profile = json!({
            "DirectPlayProfiles": [
                {"Type": "Audio", "Container": "mp3"},
                {"Type": "Video", "Container": "mp4,mkv", "VideoCodec": "h264,hevc", "AudioCodec": "aac,eac3"}],
            "TranscodingProfiles": [
                {"Type": "Video", "Protocol": "hls", "Container": "mp4", "VideoCodec": "hevc,h264",
                 "AudioCodec": "aac,ac3", "MaxAudioChannels": "2"}],
        });
        for (name, value) in change.as_object().unwrap() {
            profile[name] = value.clone();
        }
        profile
    }

    #[test]
    fn an_app_that_says_nothing_gets_the_file() {
        assert!(wish("", Value::Null).direct);
        assert!(wish("", json!({})).direct);
        assert!(wish("", able(json!({}))).direct);
        assert!(!wish("", json!({"DirectPlayProfiles": []})).direct);
        assert!(!wish("enableDirectPlay=false", Value::Null).direct);
    }

    #[test]
    fn one_line_has_to_take_all_of_the_file() {
        for (container, video, audio, direct) in [
            ("mkv", "hevc", "eac3", true),
            ("", "", "", true),
            ("matroska", "h265", "", true),
            ("mp4", "hevc", "eac3", false),
            ("mkv", "h264", "eac3", false),
            ("mkv", "hevc", "aac", false),
            ("-mkv", "hevc", "eac3", false),
            ("-avi", "-vc1", "eac3", true),
        ] {
            let line = json!({"type": "Video", "container": container, "videoCodec": video, "audioCodec": audio});
            let found = wish("", json!({"directPlayProfiles": [line]})).direct;
            assert_eq!(found, direct, "{container} {video} {audio}");
        }
    }

    #[test]
    fn conditions_hold_unless_the_file_breaks_them() {
        let with = |property: &str, condition: &str, value: &str| {
            able(
                json!({"CodecProfiles": [{"Type": "Video", "Codec": "hevc", "Conditions": [
                {"Property": property, "Condition": condition, "Value": value, "IsRequired": true}]}]}),
            )
        };
        for (property, condition, value, direct) in [
            ("VideoLevel", "LessThanEqual", "150", true),
            ("VideoLevel", "LessThanEqual", "120", false),
            ("VideoProfile", "EqualsAny", "main|main 10", true),
            ("VideoProfile", "EqualsAny", "main", false),
            ("VideoRangeType", "EqualsAny", "SDR|HDR10|HLG", true),
            ("VideoRangeType", "EqualsAny", "SDR", false),
            ("VideoRangeType", "NotEquals", "HDR10", false),
            ("Width", "GreaterThanEqual", "4000", false),
            ("RefFrames", "LessThanEqual", "1", true),
            ("Never heard of", "Equals", "x", true),
            ("VideoLevel", "Sideways", "1", true),
        ] {
            let found = wish("", with(property, condition, value));
            assert_eq!(found.direct, direct, "{property} {condition} {value}");
            assert_eq!(found.copy_video, direct, "{property} {condition} {value}");
        }
        assert!(!wish("", with("VideoRangeType", "Equals", "SDR")).hdr);
        // Of another codec, or for files that this one is not.
        let mut other = with("VideoLevel", "LessThanEqual", "10");
        other["CodecProfiles"][0]["Codec"] = json!("h264");
        assert!(wish("", other.clone()).direct);
        other["CodecProfiles"][0]["Codec"] = json!("");
        other["CodecProfiles"][0]["ApplyConditions"] =
            json!([{"Property": "Width", "Condition": "LessThanEqual", "Value": "1280"}]);
        assert!(wish("", other).direct);
    }

    #[test]
    fn av1_goes_only_to_an_app_that_names_it() {
        let mut film = film();
        film.media_streams[1].codec = Some("av1".into());
        film.media_streams[1].profile = Some("Main".into());
        let none = Abilities::default();
        let read =
            |query: &str, profile: &Value| Wish::read(&film, &Params::read(query), profile, &none);
        let line = |codec: &str| json!([{"Type": "Video", "VideoCodec": codec}]);
        for (codec, direct) in [
            ("av1,h264", true),
            ("h264,hevc", false),
            ("", false),
            ("-vc1", false),
        ] {
            let found = read("", &able(json!({"DirectPlayProfiles": line(codec)})));
            assert_eq!(found.direct, direct, "{codec}");
            assert!(direct || !found.copy_video && found.hls, "{codec}");
            // Only what an app leaves open is worth a try without a stream.
            assert_eq!(found.unsure, ["", "-vc1"].contains(&codec), "{codec}");
        }
        assert!(read("", &Value::Null).unsure);

        let eight = json!([{"Type": "Video", "Codec": "av1", "Conditions": [
            {"Property": "VideoBitDepth", "Condition": "LessThanEqual", "Value": "8"}]}]);
        let small = able(json!({"DirectPlayProfiles": line("av1"), "CodecProfiles": eight}));
        let found = read("", &small);
        assert!(!found.direct && !found.unsure && !found.copy_video);

        // Nothing but the file can reach these.
        assert!(read("enableTranscoding=false", &small).direct);
        let old = json!([{"Type": "Video", "Protocol": "http", "Container": "ts"}]);
        let old = json!({"DirectPlayProfiles": line(""), "TranscodingProfiles": old});
        assert!(read("", &able(old)).direct);
        assert!(!read("enableTranscoding=false&enableDirectPlay=false", &small).direct);

        // An administrator who knows the device has the last word.
        let able_to = |device: Abilities| {
            let every = able(json!({"DirectPlayProfiles": line("")}));
            let query = Params::default();
            (
                Wish::read(&film, &query, &every, &device).direct,
                Wish::read(&film, &query, &small, &device).direct,
            )
        };
        let av1 = Abilities {
            av1: Some(true),
            ..none
        };
        assert_eq!(able_to(av1), (true, false));
        let deep = Abilities {
            ten_bit: Some(true),
            ..av1
        };
        assert_eq!(able_to(deep), (true, true));
    }

    #[test]
    fn dolby_vision_alone_goes_only_to_an_app_that_names_it() {
        let mut film = film();
        film.media_streams[1].video_range_type = "DOVI";
        let read =
            |profile: Value| Wish::read(&film, &Params::default(), &profile, &Abilities::default());
        let ranges = |value: &str| {
            able(json!({"CodecProfiles": [{"Type": "Video", "Conditions": [
                {"Property": "VideoRangeType", "Condition": "EqualsAny", "Value": value}]}]}))
        };
        assert!(read(Value::Null).direct);
        for profile in [able(json!({})), ranges("SDR|HDR10|DOVIWithHDR10")] {
            let wish = read(profile);
            assert!(!wish.direct && !wish.copy_video);
        }
        assert!(read(ranges("SDR|DOVI")).direct);
    }

    #[test]
    fn an_app_without_hls_gets_no_stream() {
        assert!(wish("", Value::Null).hls && wish("", able(json!({}))).hls);
        let old = json!([{"Type": "Video", "Protocol": "http", "Container": "ts"}]);
        assert!(!wish("", able(json!({"TranscodingProfiles": old}))).hls);
    }

    #[test]
    fn a_limit_counts_only_when_the_file_is_above_it() {
        assert_eq!(
            wish("maxStreamingBitrate=120000000", able(json!({}))).max_kbps,
            None
        );
        let small = wish("maxStreamingBitrate=3000000", able(json!({})));
        assert!(!small.direct && small.max_kbps == Some(3000));
        assert_eq!(small.max_channels, Some(2));
    }

    #[test]
    fn a_stream_keeps_the_limits_of_what_it_is_made_of() {
        let limit = |kind: &str, codec: &str, property: &str, value: &str| {
            json!({"Type": kind, "Codec": codec, "Conditions": [
                {"Property": property, "Condition": "LessThanEqual", "Value": value}]})
        };
        let small = able(json!({"CodecProfiles": [
            limit("Video", "h264", "Width", "1280"), limit("Video", "hevc", "Width", "640"),
            limit("VideoAudio", "aac", "AudioChannels", "2"),
            limit("VideoAudio", "eac3", "AudioChannels", "8")],
            "TranscodingProfiles": [{"Type": "Video", "Protocol": "hls", "Container": "ts",
                "VideoCodec": "h264", "AudioCodec": "aac", "Conditions": [
                    {"Property": "Height", "Condition": "LessThanEqual", "Value": "600"}]}]}));
        let made = wish("", small);
        assert!(!made.direct && !made.copy_video && !made.copy_audio);
        assert_eq!((made.max_width, made.max_height), (Some(1280), Some(600)));
        assert_eq!(made.max_channels, Some(2));
    }

    #[test]
    fn a_chosen_bitmap_is_drawn_when_the_file_cannot_stay() {
        let shows = json!([{"Format": "pgssub", "Method": "Embed"}]);
        let fits = wish(
            "subtitleStreamIndex=4",
            able(json!({"SubtitleProfiles": shows})),
        );
        // The app has the track in the file. An account limit can still convert it.
        assert!(fits.direct && fits.player(&film(), Abilities::default()).burn.is_none());
        assert!(fits.address().ends_with("SubtitleStreamIndex=4"));
        let again = Wish::from_address(&Params::read(&fits.address()));
        assert_eq!(again.player(&film(), Abilities::default()).burn, Some(3));
        let sound = json!([{"Type": "Video", "Container": "mkv", "AudioCodec": "mp3"}]);
        let profile = json!({"SubtitleProfiles": shows, "DirectPlayProfiles": sound});
        let odd = wish("subtitleStreamIndex=4", able(profile));
        assert!(!odd.direct && odd.player(&film(), Abilities::default()).burn == Some(3));
        assert!(odd.address().ends_with("SubtitleStreamIndex=4"));
    }

    #[test]
    fn chosen_tracks_keep_the_numbers_of_the_app() {
        let first = json!({"CodecProfiles": [{"Type": "VideoAudio", "Conditions": [
            {"Property": "IsSecondaryAudio", "Condition": "Equals", "Value": "false"}]}]});
        assert!(wish("audioStreamIndex=2", able(first.clone())).direct);
        let second = wish("audioStreamIndex=3", able(first));
        assert!(!second.direct && second.copy_video);
        // Six channels, and the app takes two in a stream.
        assert!(!second.copy_audio);
        assert_eq!(second.player(&film(), Abilities::default()).audio, Some(2));

        let none = able(json!({"SubtitleProfiles": [{"Format": "vtt", "Method": "External"}]}));
        let drawn = wish("subtitleStreamIndex=4", none.clone());
        assert!(!drawn.direct && drawn.player(&film(), Abilities::default()).burn == Some(3));
        assert!(wish("subtitleStreamIndex=0", none.clone()).direct);
        assert!(wish("subtitleStreamIndex=-1", none).direct);
        let shows = able(json!({"SubtitleProfiles": [{"Format": "pgssub", "Method": "Embed"}]}));
        assert!(wish("subtitleStreamIndex=4", shows).direct);
    }

    #[test]
    fn the_address_says_all_of_it_again() {
        let none = able(json!({"SubtitleProfiles": []}));
        for query in [
            "enableDirectPlay=false",
            "maxStreamingBitrate=3000000&audioStreamIndex=3&subtitleStreamIndex=4",
            "allowVideoStreamCopy=false&allowAudioStreamCopy=false&maxStreamingBitrate=1",
        ] {
            let one = wish(query, none.clone());
            assert!(!one.direct);
            assert_eq!(
                Wish::from_address(&Params::read(&one.address())),
                one,
                "{query}"
            );
        }
    }
}
