use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::device::Abilities;
use crate::rights::Limits;

#[derive(Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Preset {
    #[default]
    Portable,
    Native,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SubtitleDelivery {
    #[default]
    Webvtt,
    Cues,
}

#[derive(Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "PlaybackProfile")]
pub struct Profile {
    preset: Preset,
    containers: Option<Vec<String>>,
    video_codecs: Option<Vec<String>>,
    audio_codecs: Option<Vec<String>>,
    /// Encoded audio formats the player can pass to its receiver.
    passthrough: Option<Vec<String>>,
    /// Subtitle codecs the player can render from a direct source.
    subtitle_codecs: Option<Vec<String>>,
    /// Request plain text cues in file time instead of a WebVTT track.
    subtitle_delivery: SubtitleDelivery,
    pub(super) quality: Quality,
    max_width: Option<u32>,
    max_height: Option<u32>,
    max_kbps: Option<u32>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) allow_quality_fallback: bool,
    max_channels: Option<u32>,
    /// Optional decoder limit independent of the output channel count.
    max_opus_channels: Option<u32>,
    max_sample_rate: Option<u32>,
    max_bit_depth: Option<u32>,
    /// Require the original encoded audio. Does not verify the device mixer.
    pub(super) bit_perfect: bool,
    /// The client reports that it can acquire exclusive output.
    pub(super) exclusive: bool,
    hdr: bool,
    /// The native renderer can map original PQ or HLG frames to SDR.
    client_tone_mapping: bool,
    dolby_vision: bool,
    ten_bit: Option<bool>,
    hls: Option<bool>,
    /// Accept a stream of fragmented MP4, with seeks performed through renew.
    fragmented_mp4: bool,
    /// Accept a restarted MP4 stream that begins at the keyframe before the
    /// position. `plan.stream_start_ms` then reports the real start.
    keyframe_start: bool,
    /// Compatible container/video/audio combinations reported by a browser.
    direct_formats: Option<Vec<String>>,
    /// Decoder limits by video codec. A listed codec plays only within its limits.
    /// Players other than libmpv need an entry to receive copied HEVC, AV1 or VP9.
    video_limits: Option<Vec<VideoLimit>>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) stream_start_ms: u64,
    adaptive: bool,
    /// Absolute FFprobe stream indices. Omit audio to use the default track.
    pub(super) audio_stream: Option<u32>,
    pub(super) subtitle_stream: Option<u32>,
    /// Select a forced subtitle if no subtitle index was supplied.
    pub(super) forced_subtitles: bool,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) external_subtitle: Option<ExternalSubtitle>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) intent_tracks: bool,
    #[serde(skip)]
    #[schemars(skip)]
    decoder_failed: bool,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) device: Abilities,
}

/// What one video decoder accepts.
#[derive(Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct VideoLimit {
    /// FFmpeg codec name.
    codec: String,
    /// Highest level as FFprobe reports it: 153 is HEVC 5.1, 13 is AV1 5.1.
    max_level: u32,
    /// Highest bits per sample, with 4:2:0 chroma.
    bit_depth: u32,
}

/// Delivery details that players do not see. The server derives them again for each plan.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct CopyHints {
    /// Remove Dolby Vision data and deliver the HDR10 base layer.
    pub(super) dolby_strip: bool,
    /// RFC 6381 name of the delivered audio.
    pub(super) audio_codec: Option<String>,
    /// Average source rate, when FFprobe reports it.
    pub(super) source_kbps: Option<u32>,
    /// Filter for converted video that names the colors the file leaves out.
    pub(super) missing_colors: Option<String>,
    /// Time of the first video keyframe, relative to the start of the file.
    pub(super) origin_us: u64,
}

/// FFmpeg's `setparams` for what the file does not say about its colors. Players
/// guess it from the picture size, so a smaller copy without it changes color.
/// HDR has a path of its own, and RGB has no matrix.
fn missing_colors(v: &Value) -> Option<String> {
    let known = |key: &str| match text(&v[key]) {
        "" | "unknown" | "unspecified" | "reserved" => None,
        value => Some(value.to_owned()),
    };
    let pixel = text(&v["pix_fmt"]);
    if ["rgb", "bgr", "gbr"]
        .iter()
        .any(|name| pixel.contains(name))
        || known("color_primaries").is_some_and(|name| name == "bt2020")
    {
        return None;
    }
    let size = |key: &str| positive(&v[key]).unwrap_or(0);
    let standard = match known("color_space").as_deref() {
        Some("bt709") => "bt709",
        Some("smpte170m" | "bt470bg") => "smpte170m",
        Some(_) => return None,
        None if size("width") >= 1280 || size("height") > 576 => "bt709",
        None => "smpte170m",
    };
    let missing: Vec<_> = [
        ("color_space", "colorspace", standard),
        ("color_primaries", "color_primaries", standard),
        ("color_transfer", "color_trc", standard),
        ("color_range", "range", "tv"),
    ]
    .into_iter()
    .filter(|(key, ..)| known(key).is_none())
    .map(|(_, option, value)| format!("{option}={value}"))
    .collect();
    (!missing.is_empty()).then(|| format!("setparams={}", missing.join(":")))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub(super) struct ExternalSubtitle {
    pub(super) file_id: Uuid,
    #[serde(serialize_with = "subtitle_revision")]
    pub(super) revision: String,
}

fn subtitle_revision<S: serde::Serializer>(stamp: &str, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(&hex::encode(crate::account::digest(stamp)))
}

/// What a player of a compatible API takes of one file. Tracks have the numbers
/// of FFprobe.
#[derive(Clone, Debug, Default)]
pub(in crate::http) struct AppPlayer {
    /// The file as it is. The rest then counts only for the account's limits.
    pub direct: bool,
    /// The picture can stay as it is in a stream.
    pub copy_video: bool,
    pub copy_audio: bool,
    /// Segments of MP4, not only of MPEG-TS.
    pub mp4: bool,
    pub hdr: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_kbps: Option<u32>,
    pub max_channels: Option<u32>,
    pub audio: Option<u32>,
    /// A bitmap subtitle that the app cannot show.
    pub burn: Option<u32>,
    pub device: Abilities,
}

impl Profile {
    /// The profile of such a player for a file. The largest picture and the
    /// channels are for what Heya makes. They are no reason to make it.
    pub(super) fn of_app(
        player: &AppPlayer,
        probe: &Value,
        extension: &str,
        limits: &Limits,
    ) -> Self {
        let mut free = AppPlayer {
            max_width: None,
            max_height: None,
            max_channels: None,
            ..player.clone()
        };
        let profile = Self::for_app(&free, probe);
        let Ok(plan) = decide(probe, &profile, extension, limits) else {
            return profile;
        };
        if plan.action == Action::Transcode {
            free.max_width = player.max_width;
            free.max_height = player.max_height;
        }
        if plan.action != Action::Direct && !plan.copy_audio {
            free.max_channels = player.max_channels;
        }
        Self::for_app(&free, probe)
    }

    fn for_app(player: &AppPlayer, probe: &Value) -> Self {
        let streams = probe["streams"].as_array().map_or(&[][..], Vec::as_slice);
        let codec = |kind: &str, index| {
            let found = select(streams, kind, index).ok().flatten();
            found.map_or("", |stream| text(&stream["codec_name"]))
        };
        let (video, audio) = (codec("video", None), codec("audio", player.audio));
        let list = |own: &str, copied: bool, made: &str| {
            let own = Some(own).filter(|own| copied && !own.is_empty() && *own != made);
            Some(own.into_iter().chain([made]).map(str::to_owned).collect())
        };
        let common = Self {
            video_codecs: list(video, player.direct || player.copy_video, "h264"),
            audio_codecs: list(audio, player.direct || player.copy_audio, "aac"),
            audio_stream: player.audio,
            subtitle_stream: player.burn,
            ten_bit: Some(true),
            device: player.device,
            ..Self::default()
        };
        if player.direct {
            let own = text(&probe["format"]["format_name"]).split(',').next();
            let native = Self {
                preset: Preset::Native,
                ..Self::default()
            };
            let known = native.containers().iter().copied().chain(own);
            return Self {
                preset: Preset::Native,
                containers: Some(known.map(str::to_owned).collect()),
                max_channels: Some(32),
                hdr: true,
                dolby_vision: true,
                ..common
            };
        }
        let modern = player.copy_video && player.mp4 && modern_codec(video);
        Self {
            preset: Preset::Portable,
            // The file as it is does not fit, whatever is in it.
            containers: Some(Vec::new()),
            passthrough: Some(
                player
                    .copy_audio
                    .then(|| audio.to_owned())
                    .into_iter()
                    .collect(),
            ),
            // The app has judged the level. Without an entry nothing is copied.
            video_limits: modern.then(|| {
                vec![VideoLimit {
                    codec: video.to_owned(),
                    max_level: u32::MAX,
                    bit_depth: 10,
                }]
            }),
            hdr: player.hdr,
            max_width: player.max_width.map(|n| n.clamp(64, 8192)),
            max_height: player.max_height.map(|n| n.clamp(64, 8192)),
            max_kbps: player.max_kbps.map(|n| n.clamp(300, 200_000)),
            max_channels: Some(player.max_channels.unwrap_or(8).clamp(1, 32)),
            decoder_failed: !player.copy_video,
            ..common
        }
    }

    /// The native music player names one of these bitrates to get a smaller copy
    /// of a song. It reads only seekable files, so the plan never streams it.
    pub(super) fn take_music_quality(&mut self) -> Option<u32> {
        if self.hls != Some(false) || self.fragmented_mp4 {
            return None;
        }
        let kbps = self
            .max_kbps
            .filter(|kbps| matches!(kbps, 128 | 192 | 256 | 320))?;
        self.max_kbps = None;
        (!self.bit_perfect && !self.exclusive).then_some(kbps)
    }

    /// The player reads only whole, seekable files: it takes no converted
    /// stream, so a limit reaches it as a smaller copy.
    pub(super) fn seekable_files_only(&self) -> bool {
        self.hls == Some(false) && !self.fragmented_mp4
    }

    /// For a player of whole files that names what it reads, and AAC in MP4 is
    /// among it: this profile as if it also read `probe`. Heya converts such a
    /// song to the format that the player does read.
    pub(super) fn with_copy(&self, probe: &Value, extension: &str) -> Option<Self> {
        let names =
            |list: &Option<Vec<String>>, value| list.is_some() && supports(list, &[], value);
        if !self.seekable_files_only()
            || self.bit_perfect
            || self.exclusive
            || !names(&self.containers, "mp4")
            || !names(&self.audio_codecs, "aac")
            || self.max_sample_rate.is_some_and(|rate| rate < 48_000)
        {
            return None;
        }
        let codecs = probe["streams"].as_array()?.iter();
        Some(Self {
            containers: Some(vec![container_name(probe, extension).to_owned()]),
            audio_codecs: Some(
                codecs
                    .filter(|stream| stream["codec_type"] == "audio")
                    .map(|stream| text(&stream["codec_name"]).to_owned())
                    .collect(),
            ),
            max_channels: Some(32),
            audio_stream: self.audio_stream,
            ..Self::whole_files()
        })
    }

    /// The bitrate of such a copy: the best one, within what the player asked.
    pub(super) fn copy_kbps(&self) -> u32 {
        let most = self.max_kbps.unwrap_or(320);
        let rates = [320, 256, 192];
        rates.into_iter().find(|kbps| *kbps <= most).unwrap_or(128)
    }

    /// A player that reads whole files in any common format and tells no more.
    pub(super) fn whole_files() -> Self {
        Self {
            preset: Preset::Native,
            hls: Some(false),
            ..Self::default()
        }
    }

    pub(super) fn compatible_stream(&mut self) {
        self.decoder_failed = true;
    }

    fn containers(&self) -> &[&str] {
        match self.preset {
            Preset::Portable => &["mp4", "mp3"],
            Preset::Native => &[
                "mp4", "mkv", "webm", "avi", "asf", "mpeg", "mpegts", "ogg", "mp3", "flac", "wav",
                "aac", "aiff",
            ],
        }
    }

    fn video_codecs(&self) -> &[&str] {
        match self.preset {
            Preset::Portable => &["h264"],
            Preset::Native => &[
                "h264",
                "hevc",
                "av1",
                "vp9",
                "vp8",
                "mpeg2video",
                "mpeg4",
                "vc1",
            ],
        }
    }

    pub(super) fn renders_subtitle(&self, codec: &str) -> bool {
        self.subtitle_codecs.as_ref().map_or_else(
            || {
                matches!(self.preset, Preset::Native)
                    && (text_subtitle(codec) || bitmap_subtitle(codec))
            },
            |codecs| codecs.iter().any(|entry| entry.eq_ignore_ascii_case(codec)),
        )
    }

    fn accepts_passthrough(&self, codec: &str) -> bool {
        matches!(codec, "ac3" | "eac3" | "dts" | "truehd")
            && supports(&self.passthrough, &[], codec)
    }

    fn audio_codecs(&self) -> &[&str] {
        match self.preset {
            Preset::Portable => &["aac", "mp3"],
            Preset::Native => &[
                "aac",
                "mp3",
                "ac3",
                "eac3",
                "dts",
                "flac",
                "truehd",
                "opus",
                "vorbis",
                "pcm_s16le",
                "pcm_s24le",
                "pcm_s32le",
                "pcm_f32le",
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "PlaybackAction")]
pub enum Action {
    Direct,
    Remux,
    ConvertAudio,
    Transcode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "VideoQuality")]
pub(super) enum Quality {
    #[default]
    Auto,
    Original,
    #[serde(rename = "2160p")]
    P2160,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "480p")]
    P480,
    #[serde(rename = "360p")]
    P360,
    #[serde(rename = "240p")]
    P240,
}

const QUALITY_PRESETS: [(Quality, &str, u32, u32, u32); 7] = [
    (Quality::P2160, "2160p", 3840, 2160, 20_000),
    (Quality::P1440, "1440p", 2560, 1440, 14_000),
    (Quality::P1080, "1080p", 1920, 1080, 8_000),
    (Quality::P720, "720p", 1280, 720, 4_000),
    (Quality::P480, "480p", 854, 480, 2_500),
    (Quality::P360, "360p", 640, 360, 1_400),
    (Quality::P240, "240p", 426, 240, 700),
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
struct QualityOption {
    id: Quality,
    label: String,
    max_kbps: Option<u32>,
    output: PlaybackOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum DynamicRange {
    Sdr,
    Hdr10,
    Hlg,
    DolbyVision,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlaybackOutput {
    #[serde(default)]
    pub(super) dynamic_range: Option<DynamicRange>,
    pub container: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    /// Observed input rate or target elementary stream rate, in kilobits per second.
    pub kbps: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rendition {
    pub width: u32,
    pub height: u32,
    pub kbps: u32,
}
impl Rendition {
    /// Allow for transport overhead and short peaks above the encoder target.
    pub fn bandwidth(self) -> u32 {
        (self.kbps + self.kbps.div_ceil(8) + 16) * 1000
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PlaybackPlan")]
pub struct Plan {
    pub action: Action,
    #[serde(default)]
    quality: Quality,
    #[serde(default)]
    quality_options: Vec<QualityOption>,
    #[serde(default)]
    pub(super) source_dynamic_range: Option<DynamicRange>,
    /// File-relative time at the beginning of a restarted MP4 stream.
    #[serde(default)]
    pub stream_start_ms: u64,
    pub reasons: Vec<String>,
    pub duration_ms: u64,
    pub video: Option<u32>,
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
    #[serde(default)]
    pub(super) subtitle_vtt: bool,
    #[serde(default)]
    pub(super) subtitle_delivery: SubtitleDelivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) external_subtitle: Option<ExternalSubtitle>,
    /// Input container and codecs from FFprobe.
    pub container: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub copy_audio: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    #[serde(default)]
    pub passthrough: bool,
    pub height: u32,
    pub kbps: u32,
    pub channels: u32,
    pub tone_map: bool,
    /// Render this original stream through the client's SDR tone mapper.
    #[serde(default)]
    pub client_tone_mapping: bool,
    pub deinterlace: bool,
    pub workload: String,
    /// Absent on sessions created before output reporting.
    #[serde(default)]
    pub output: Option<PlaybackOutput>,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub burn_subtitle: bool,
    #[serde(default)]
    adaptive: bool,
    /// Highest to lowest. Empty for direct play and single-rendition HLS.
    #[serde(default)]
    pub renditions: Vec<Rendition>,
    #[serde(skip)]
    #[schemars(skip)]
    pub(super) copy: CopyHints,
}

impl Plan {
    pub(super) fn quality_name(&self) -> &'static str {
        match self.quality {
            Quality::Auto => "auto",
            Quality::Original => "original",
            Quality::P2160 => "2160p",
            Quality::P1440 => "1440p",
            Quality::P1080 => "1080p",
            Quality::P720 => "720p",
            Quality::P480 => "480p",
            Quality::P360 => "360p",
            Quality::P240 => "240p",
        }
    }

    /// Conversion has to apply the Dolby Vision data.
    pub(super) fn reshapes_dolby_vision(&self) -> bool {
        reshaped(&self.workload)
    }

    pub fn fragmented(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.container == "fmp4")
    }

    /// Copied video in fragmented MP4 HLS segments. libmpv receives all copies
    /// this way. Other players receive H.264 in TS.
    pub fn segmented_mp4(&self) -> bool {
        self.action != Action::Direct && self.output.as_ref().is_some_and(|o| o.container == "mp4")
    }

    /// Whether the player decodes the source video from a repackaged stream.
    pub fn copies_video(&self) -> bool {
        matches!(self.action, Action::Remux | Action::ConvertAudio) && self.video.is_some()
    }

    /// Whether copied segments are cut from MP4 fragments, in decode order.
    pub fn cuts_fragments(&self) -> bool {
        self.copies_video() && !self.fragmented() && fragment_source(&self.container)
    }

    pub fn keyframe_fallback(&mut self, profile: &Profile) -> Result<(), &'static str> {
        self.convert_video(profile, "keyframe_spacing")
    }

    /// Replace a copy plan with conversion when the copy cannot be delivered.
    pub fn convert_video(&mut self, profile: &Profile, reason: &str) -> Result<(), &'static str> {
        if !supports(&profile.video_codecs, profile.video_codecs(), "h264") {
            return Err("no_compatible_output");
        }
        if self.height < 2 {
            return Err("unknown_video_size");
        }
        if self.kbps < 256 {
            return Err("bitrate_too_low");
        }
        if self.audio.is_some() && !self.passthrough {
            if !profile.bit_perfect
                && supports(&profile.audio_codecs, profile.audio_codecs(), "aac")
            {
                self.copy_audio = false;
                if let Some(output) = &mut self.output {
                    output.audio_codec = Some("aac".into());
                    output.channels = Some(self.channels);
                }
            } else if profile.max_kbps.is_some() {
                return Err("no_compatible_output");
            }
        }
        // Converted HDR is tone mapped, at no more than 1080p.
        if matches!(
            self.source_dynamic_range,
            Some(DynamicRange::Hdr10 | DynamicRange::Hlg | DynamicRange::DolbyVision)
        ) {
            let (mut cap_width, mut cap_height) = (1920, 1080);
            if self.height > self.width {
                std::mem::swap(&mut cap_width, &mut cap_height);
            }
            let scale = (f64::from(cap_width) / f64::from(self.width.max(1)))
                .min(f64::from(cap_height) / f64::from(self.height))
                .min(1.0);
            if self.width > 0 {
                self.width = even((f64::from(self.width) * scale).floor() as u32);
            }
            self.height = even((f64::from(self.height) * scale).floor() as u32);
            self.kbps = self.kbps.min(default_rate(self.height));
            self.tone_map = true;
            self.workload = self.workload.replace("/tone=false/", "/tone=true/");
            if let Some(output) = &mut self.output {
                output.dynamic_range = Some(DynamicRange::Sdr);
            }
        }
        self.copy.dolby_strip = false;
        self.transcode();
        if let Some(output) = self.output.as_ref()
            && let Some(choice) = self
                .quality_options
                .iter_mut()
                .find(|q| q.id == self.quality)
        {
            choice.output = output.clone();
        }
        self.reasons.push(reason.into());
        Ok(())
    }

    pub fn transcode(&mut self) {
        self.action = Action::Transcode;
        if let Some(output) = &mut self.output {
            if output.container == "mp4" {
                output.container = "mpegts".into();
            }
            output.video_codec = Some("h264".into());
            output.width = (self.width > 0).then_some(self.width);
            output.height = (self.height > 0).then_some(self.height);
            output.kbps = Some(self.kbps);
        }
        if !self.adaptive || self.width == 0 {
            return;
        }
        let mut variants = vec![self.rendition()];
        for height in [1080, 720, 480, 360, 240] {
            let last = variants.last().unwrap();
            if height * 5 > last.height * 4 {
                continue;
            }
            let kbps = default_rate(height).min(last.kbps * 2 / 3);
            if kbps < 256 {
                break;
            }
            let width = even(self.width * height / self.height);
            variants.push(Rendition {
                width,
                height,
                kbps,
            });
            if variants.len() == 3 {
                break;
            }
        }
        if variants.len() > 1 {
            self.renditions = variants;
        }
    }

    pub fn rendition(&self) -> Rendition {
        Rendition {
            width: self.width,
            height: self.height,
            kbps: self.kbps,
        }
    }
}

fn container_name<'a>(probe: &'a Value, extension: &str) -> &'a str {
    let names = text(&probe["format"]["format_name"]);
    match names.split(',').next().unwrap_or("") {
        "mov" => "mp4",
        "matroska" if extension.eq_ignore_ascii_case("webm") => "webm",
        "matroska" => "mkv",
        name => name,
    }
}

fn supports(list: &Option<Vec<String>>, defaults: &[&str], value: &str) -> bool {
    match list {
        Some(codecs) => codecs.iter().any(|e| e.eq_ignore_ascii_case(value)),
        None => defaults.contains(&value),
    }
}
fn modern_codec(codec: &str) -> bool {
    matches!(codec, "hevc" | "av1" | "vp9")
}
/// Source containers whose timestamps survive a copy into MP4.
fn fragment_source(container: &str) -> bool {
    matches!(container, "mp4" | "mkv" | "webm" | "mpegts")
}
fn number(v: &Value) -> u32 {
    v.as_u64().unwrap_or_default().min(u32::MAX as u64) as u32
}
pub(super) fn positive(v: &Value) -> Option<u32> {
    let value = v
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| number(v));
    (value > 0).then_some(value)
}

pub(super) fn bit_depth(stream: &Value) -> Option<u32> {
    positive(&stream["bits_per_raw_sample"]).or_else(|| positive(&stream["bits_per_sample"]))
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rate(v: &Value) -> Option<u32> {
    let bps: u64 = text(v).parse().ok()?;
    u32::try_from(bps.div_ceil(1000)).ok().filter(|n| *n > 0)
}
pub(super) fn select<'a>(
    streams: &'a [Value],
    kind: &str,
    index: Option<u32>,
) -> Result<Option<&'a Value>, &'static str> {
    let mut tracks = streams.iter().filter(|s| {
        s["codec_type"] == kind
            && s["disposition"]["attached_pic"] != 1
            && s["index"]
                .as_u64()
                .is_some_and(|index| u32::try_from(index).is_ok())
    });
    if let Some(i) = index {
        return tracks
            .find(|s| s["index"] == i)
            .map(Some)
            .ok_or("invalid_stream");
    }
    Ok(tracks
        .clone()
        .find(|s| s["disposition"]["default"] == 1)
        .or_else(|| tracks.next()))
}

fn subtitle<'a>(
    streams: &'a [Value],
    p: &Profile,
    audio: &Value,
) -> Result<Option<&'a Value>, &'static str> {
    if p.subtitle_stream.is_some() {
        return select(streams, "subtitle", p.subtitle_stream);
    }
    if !p.forced_subtitles {
        return Ok(None);
    }
    let language = text(&audio["tags"]["language"]);
    let mut forced = streams
        .iter()
        .filter(|s| s["codec_type"] == "subtitle" && s["disposition"]["forced"] == 1);
    Ok(forced
        .clone()
        .find(|s| !language.is_empty() && s["tags"]["language"] == language)
        .or_else(|| forced.next()))
}

fn even(n: u32) -> u32 {
    (n & !1).max(2)
}

pub(super) fn display_size(video: &Value) -> (u32, u32) {
    let mut width = number(&video["width"]);
    let mut height = number(&video["height"]);
    if let Some((num, den)) = text(&video["sample_aspect_ratio"]).split_once(':')
        && let (Ok(num), Ok(den)) = (num.parse::<u32>(), den.parse::<u32>())
        && num > 0
        && den > 0
    {
        width = (u64::from(width) * u64::from(num) / u64::from(den)).min(u32::MAX as u64) as u32;
    }
    if video["side_data_list"].as_array().is_some_and(|list| {
        list.iter().any(|side| {
            side["rotation"]
                .as_i64()
                .is_some_and(|r| r.rem_euclid(180) == 90)
        })
    }) {
        std::mem::swap(&mut width, &mut height);
    }
    (width, height)
}

fn default_rate(height: u32) -> u32 {
    match height {
        0 => 160,
        1..=240 => 600,
        241..=360 => 1100,
        361..=480 => 1800,
        481..=720 => 3500,
        721..=1080 => 6000,
        _ => 12000,
    }
}

/// Ends the workload of a plan that reshapes. The workload stays with the plan.
const RESHAPED: &str = "/dovi-reshape";

pub(super) fn reshaped(workload: &str) -> bool {
    workload.ends_with(RESHAPED)
}

pub(super) fn text_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "ass" | "ssa" | "webvtt" | "mov_text" | "text"
    )
}

pub(super) fn bitmap_subtitle(codec: &str) -> bool {
    matches!(codec, "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle")
}

/// How a player gets one file, within what the account may receive. A file
/// that only the account's limits stand in the way of is `quality_not_allowed`
/// or `conversion_not_allowed`.
///
/// The previews page keeps the name that follows from this plan: raise
/// `prepared::NAMES` with a change that gives a file another stream or
/// duration, or lets another file be planned.
pub fn decide(
    probe: &Value,
    profile: &Profile,
    extension: &str,
    limits: &Limits,
) -> Result<Plan, &'static str> {
    let result = decide_or_fall_back(probe, profile, extension, limits);
    match result {
        Err(code)
            if *limits != Limits::NONE
                && code != "conversion_not_allowed"
                && decide_or_fall_back(probe, profile, extension, &Limits::NONE).is_ok() =>
        {
            Err("quality_not_allowed")
        }
        result => result,
    }
}

fn decide_or_fall_back(
    probe: &Value,
    profile: &Profile,
    extension: &str,
    limits: &Limits,
) -> Result<Plan, &'static str> {
    let result = decide_quality(probe, profile, extension, limits);
    if result.is_err() && profile.allow_quality_fallback && profile.quality != Quality::Auto {
        let mut fallback = profile.clone();
        fallback.quality = Quality::Auto;
        let mut plan = decide_quality(probe, &fallback, extension, limits)?;
        plan.reasons.push("quality_fallback".into());
        return Ok(plan);
    }
    result
}

impl Plan {
    pub(super) fn offer_qualities(
        &mut self,
        probe: &Value,
        profile: &Profile,
        extension: &str,
        limits: &Limits,
    ) {
        let Some(video) = probe["streams"].as_array().and_then(|streams| {
            let index = self.video?;
            streams.iter().find(|stream| stream["index"] == index)
        }) else {
            return;
        };
        let (width, height) = display_size(video);
        let (long, short) = (width.max(height), width.min(height));
        let known_size = short > 0;
        let hdr = matches!(
            self.source_dynamic_range,
            Some(DynamicRange::Hdr10 | DynamicRange::Hlg | DynamicRange::DolbyVision)
        );
        let presets = [
            (Quality::Auto, "Automatic", 0, 0, 0),
            (Quality::Original, "Original", 0, 0, 0),
        ]
        .into_iter()
        .chain(QUALITY_PRESETS);
        for (id, label, w, h, kbps) in presets {
            let current = id == self.quality;
            if !current
                && kbps > 0
                && (!known_size
                    || hdr && h > 1080
                    || id != Quality::P240 && long < w && short < h
                    // A preset above the account's limits is not offered.
                    || limits.picture().is_some_and(|(_, rows)| h > rows)
                    || limits
                        .max_video_kbps
                        .is_some_and(|most| u32::try_from(most).is_ok_and(|most| kbps > most)))
            {
                continue;
            }
            let output = if current {
                self.output.clone()
            } else {
                let mut candidate = profile.clone();
                candidate.quality = id;
                decide_quality(probe, &candidate, extension, limits)
                    .ok()
                    .and_then(|plan| plan.output)
            };
            if let Some(output) = output {
                self.quality_options.push(QualityOption {
                    id,
                    label: label.into(),
                    max_kbps: if id == Quality::Auto {
                        profile.max_kbps
                    } else {
                        (kbps > 0).then_some(kbps)
                    },
                    output,
                });
            }
        }
    }
}

fn decide_quality(
    probe: &Value,
    p: &Profile,
    extension: &str,
    limits: &Limits,
) -> Result<Plan, &'static str> {
    let max_channels = p.max_channels.unwrap_or(match p.preset {
        Preset::Portable => 2,
        Preset::Native => 8,
    });
    if !(1..=32).contains(&max_channels)
        || p.direct_formats
            .as_ref()
            .is_some_and(|formats| formats.len() > 48 || formats.iter().any(|name| name.len() > 64))
        || p.video_limits
            .as_ref()
            .is_some_and(|limits| limits.len() > 16 || limits.iter().any(|l| l.codec.len() > 16))
        || p.max_opus_channels.is_some_and(|n| !(1..=32).contains(&n))
        || p.max_sample_rate
            .is_some_and(|n| !(8000..=1_536_000).contains(&n))
        || p.max_bit_depth.is_some_and(|n| !(8..=64).contains(&n))
        || [p.max_width, p.max_height]
            .into_iter()
            .flatten()
            .any(|n| !(64..=8192).contains(&n))
        || p.max_kbps.is_some_and(|b| !(64..=200000).contains(&b))
    {
        return Err("invalid_profile");
    }
    if probe["encrypted"] == true {
        return Err("encrypted");
    }
    let streams = probe["streams"].as_array().ok_or("not_playable")?;
    let video = select(streams, "video", None)?;
    let audio = select(streams, "audio", p.audio_stream)?;
    if video.is_none() && audio.is_none() {
        return Err("not_playable");
    }
    let v = video.unwrap_or(&Value::Null);
    let a = audio.unwrap_or(&Value::Null);
    let sub = subtitle(streams, p, a)?;
    let fmt = &probe["format"];
    let container = container_name(probe, extension);
    let duration = text(&fmt["duration"]).parse::<f64>().unwrap_or_default();
    let kbps = rate(&fmt["bit_rate"]);
    let vc = text(&v["codec_name"]);
    let ac = text(&a["codec_name"]);
    let pixel = text(&v["pix_fmt"]);
    let transfer = text(&v["color_transfer"]);
    let pq_or_hlg = matches!(transfer, "smpte2084" | "arib-std-b67");
    let dolby = crate::library::probe::dolby_vision(v);
    let hdr = pq_or_hlg || dolby.is_some();
    let source_dynamic_range = video.map(|_| match (dolby, transfer) {
        (Some(_), _) => DynamicRange::DolbyVision,
        (_, "smpte2084") => DynamicRange::Hdr10,
        (_, "arib-std-b67") => DynamicRange::Hlg,
        (
            _,
            "bt709" | "gamma22" | "gamma28" | "smpte170m" | "smpte240m" | "iec61966-2-1"
            | "bt2020-10" | "bt2020-12",
        ) => DynamicRange::Sdr,
        _ => DynamicRange::Unknown,
    });
    // Profile 7 and profile 8.1 carry an HDR10 picture under the Dolby Vision
    // data.
    let hdr10_under_dolby = text(&v["codec_name"]) == "hevc"
        && transfer == "smpte2084"
        && matches!(dolby, Some(7 | 8))
        && matches!(text(&v["color_primaries"]), "" | "bt2020");
    let local_map = matches!(p.preset, Preset::Native)
        && p.client_tone_mapping
        && !p.hdr
        && pq_or_hlg
        && (dolby.is_none() || hdr10_under_dolby);
    let high = text(&v["bits_per_raw_sample"])
        .parse::<u32>()
        .is_ok_and(|n| n > 8)
        || ["10", "12", "14", "16", "48", "64"]
            .iter()
            .any(|d| pixel.contains(d));
    let (width, height) = display_size(v);
    let portrait = height > width;
    let manual = QUALITY_PRESETS.iter().find(|preset| preset.0 == p.quality);
    if p.quality != Quality::Auto && video.is_none()
        || manual.is_some() && (width < 2 || height < 2)
    {
        return Err("quality_unavailable");
    }
    let (max_width, max_height, max_kbps) = match manual {
        Some(&(_, _, w, h, kbps)) if portrait => (Some(h), Some(w), Some(kbps)),
        Some(&(_, _, w, h, kbps)) => (Some(w), Some(h), Some(kbps)),
        None if p.quality == Quality::Original => (None, None, None),
        None => (p.max_width, p.max_height, p.max_kbps),
    };
    // Without conversion the file is all there is, so it is worth a try.
    let device = if limits.may_convert_video {
        p.device
    } else {
        Abilities::default()
    };
    let limits = &Limits {
        max_video_height: limits
            .max_video_height
            .into_iter()
            .chain(device.max_height)
            .min(),
        ..*limits
    };
    // The account's limits hold whatever the player asks for.
    let lower = |asked: Option<u32>, most: Option<u32>| asked.into_iter().chain(most).min();
    let picture = limits.picture().filter(|_| video.is_some());
    let picture = picture.map(|(long, short)| {
        if portrait {
            (short, long)
        } else {
            (long, short)
        }
    });
    let max_width = lower(max_width, picture.map(|(width, _)| width));
    let max_height = lower(max_height, picture.map(|(_, height)| height));
    let rate_limit = if video.is_some() {
        limits.max_video_kbps
    } else {
        limits.max_music_kbps
    };
    let max_kbps = lower(
        max_kbps,
        rate_limit.and_then(|rate| u32::try_from(rate).ok()),
    );
    // Missing transfer tags alone are common. Wide-gamut high-bit-depth material
    // or HDR side data without a recognized transfer cannot be mapped faithfully.
    let ambiguous_hdr = source_dynamic_range == Some(DynamicRange::Unknown)
        && (high && v["color_primaries"] == "bt2020"
            || v["side_data_list"].as_array().is_some_and(|sides| {
                sides.iter().any(|side| {
                    matches!(
                        text(&side["side_data_type"]),
                        "Mastering display metadata"
                            | "Content light level metadata"
                            | "HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"
                    )
                })
            }));
    let channels = number(&a["channels"]);
    let max_channels = if ac == "opus" {
        max_channels.min(p.max_opus_channels.unwrap_or(max_channels))
    } else {
        max_channels
    };
    let hz = positive(&a["sample_rate"]);
    let lower_rate = p
        .max_sample_rate
        .is_some_and(|max| hz.is_some_and(|n| n > max));
    let lower_depth = p
        .max_bit_depth
        .is_some_and(|max| bit_depth(a).is_some_and(|n| n > max));
    let deinterlace = matches!(text(&v["field_order"]), "tt" | "bb" | "tb" | "bt");
    let limit_rate = max_kbps.is_some_and(|b| kbps.is_none_or(|n| n > b));
    let video_supports = |codec| supports(&p.video_codecs, p.video_codecs(), codec);
    let silent = device.sound(ac) == Some(false);
    let audio_supports =
        |codec| supports(&p.audio_codecs, p.audio_codecs(), codec) && !(silent && codec == ac);
    let decoder = p.video_limits.as_ref().and_then(|limits| {
        limits
            .iter()
            .find(|limit| limit.codec.eq_ignore_ascii_case(vc))
    });
    let video_depth = positive(&v["bits_per_raw_sample"]).unwrap_or(match pixel {
        p if p.contains("p12") => 12,
        _ if high => 10,
        _ => 8,
    });
    let chroma_420 = matches!(
        pixel,
        "yuv420p" | "yuvj420p" | "yuv420p10le" | "yuv420p12le"
    );
    // FFprobe seldom reports a VP9 level. Bound those files by size instead.
    let level = number(&v["level"]);
    let above_level = decoder.is_some_and(|limit| {
        if level == 0 {
            vc != "vp9" || width.max(height) > 4096
        } else {
            level > limit.max_level
        }
    });
    // The player shows the HDR10 picture on an HDR display, or maps it to SDR.
    // libmpv ignores the Dolby Vision data, so it can play the original file.
    // Browsers receive a copy without that data.
    let base_layer = hdr10_under_dolby && (p.hdr || local_map);

    let mut reasons = Vec::new();
    let mut transcode = false;
    for (condition, reason) in [
        (manual.is_some(), "manual_quality"),
        (video.is_some() && p.decoder_failed, "decoder_failed"),
        (video.is_some() && !video_supports(vc), "video_codec"),
        (device.video(vc) == Some(false), "device_video_codec"),
        (hdr && device.hdr == Some(false), "device_hdr"),
        (
            video.is_some() && video_depth > 8 && device.ten_bit == Some(false),
            "device_bit_depth",
        ),
        (hdr && !p.hdr && !local_map, "hdr"),
        (
            dolby.is_some() && !p.dolby_vision && !base_layer,
            "dolby_vision",
        ),
        (
            decoder.map_or_else(
                || high && !p.ten_bit.unwrap_or(matches!(p.preset, Preset::Native)),
                |limit| video_depth > limit.bit_depth,
            ),
            "bit_depth",
        ),
        (above_level, "video_level"),
        (decoder.is_some() && !chroma_420, "pixel_format"),
        (
            vc == "h264"
                && matches!(p.preset, Preset::Portable)
                && !high
                && !matches!(pixel, "" | "yuv420p" | "yuvj420p"),
            "pixel_format",
        ),
        (
            max_height.is_some_and(|h| h < height) || max_width.is_some_and(|w| w < width),
            "resolution",
        ),
        (video.is_some() && limit_rate, "bitrate"),
    ] {
        if condition {
            reasons.push(reason.into());
            transcode = true;
        }
    }
    let passthrough = audio.is_some()
        && !silent
        && p.accepts_passthrough(ac)
        && channels <= max_channels
        && !lower_rate
        && !lower_depth;
    let audio_compatible = audio.is_none()
        || ((audio_supports(ac) || passthrough)
            && channels <= max_channels
            && !lower_rate
            && !lower_depth);
    // Portable players cannot reliably select a non-default stream from
    // the original container. The converted stream carries just the selected track.
    let alternate_audio = p.intent_tracks
        && matches!(p.preset, Preset::Portable)
        && audio.is_some_and(|track| select(streams, "audio", None).ok().flatten() != Some(track));
    let format_mismatch = video.is_some()
        && p.direct_formats.as_ref().is_some_and(|formats| {
            let combination = format!("{container}/{vc}/{ac}");
            !formats.contains(&combination)
        });
    for (condition, reason) in [
        (
            !supports(&p.containers, p.containers(), container),
            "container",
        ),
        (
            audio.is_some() && !audio_supports(ac) && !passthrough,
            "audio_codec",
        ),
        (alternate_audio, "audio_track"),
        (format_mismatch, "browser_format"),
        (
            base_layer && !p.dolby_vision && matches!(p.preset, Preset::Portable),
            "dolby_vision_removed",
        ),
        // Safari plays HEVC in MP4 only under the hvc1 tag.
        (
            vc == "hevc"
                && matches!(p.preset, Preset::Portable)
                && container == "mp4"
                && !matches!(text(&v["codec_tag_string"]), "hvc1" | "dvh1"),
            "codec_tag",
        ),
        (channels > max_channels, "channels"),
        (lower_rate, "audio_sample_rate"),
        (lower_depth, "audio_bit_depth"),
        (video.is_none() && limit_rate, "bitrate"),
    ] {
        if condition {
            reasons.push(reason.into());
        }
    }
    let mut burn_subtitle = false;
    let mut subtitle_vtt = p.external_subtitle.is_some();
    if let Some(s) = sub {
        let codec = text(&s["codec_name"]);
        let direct_subtitle = reasons.is_empty()
            && p.renders_subtitle(codec)
            && p.subtitle_delivery != SubtitleDelivery::Cues;
        if !direct_subtitle {
            if text_subtitle(codec) {
                subtitle_vtt = true;
            } else if bitmap_subtitle(codec) && video.is_some() {
                burn_subtitle = true;
                transcode = true;
                reasons.push("subtitle_burn".into());
            } else {
                return Err("unsupported_subtitle");
            }
        }
    }
    let direct = reasons.is_empty();
    if p.quality == Quality::Original && !direct {
        return Err("quality_unavailable");
    }
    if ambiguous_hdr && (!direct || !p.hdr) {
        return Err("unsupported_dynamic_range");
    }
    // The local path only applies to an original file. Converted video
    // uses the same server tone mapping as an ordinary SDR client.
    if local_map && !direct {
        reasons.push("hdr".into());
        transcode = true;
    }
    let fragmented = !direct
        && p.hls == Some(false)
        && p.fragmented_mp4
        && video.is_some()
        && supports(&p.containers, p.containers(), "mp4");
    if !direct && !fragmented && !p.hls.unwrap_or(true) {
        return Err("no_compatible_output");
    }
    // A copy from an arbitrary input offset can expose frames from the
    // preceding keyframe. Decode pre-roll and start a fresh GOP on a seek.
    if fragmented && p.stream_start_ms > 0 && !p.keyframe_start && !transcode {
        transcode = true;
        reasons.push("precise_seek".into());
    }
    if !direct && !(0.05..=172800.0).contains(&duration) {
        return Err("unknown_duration");
    }
    let copies_modern = video.is_some()
        && modern_codec(vc)
        && matches!(pixel, "yuv420p" | "yuvj420p" | "yuv420p10le")
        && !deinterlace
        && (dolby.is_none() || base_layer)
        && fragment_source(container)
        && (matches!(p.preset, Preset::Native) || decoder.is_some())
        && (!fragmented
            || p.direct_formats.as_ref().is_none_or(|formats| {
                let audio = if audio.is_some() { "aac" } else { "" };
                formats.contains(&format!("mp4/{vc}/{audio}"))
            }));
    if !direct
        && video.is_some()
        && !copies_modern
        && (vc != "h264" || !matches!(pixel, "" | "yuv420p" | "yuvj420p") || hdr || deinterlace)
        && !transcode
    {
        transcode = true;
        reasons.push(
            if fragmented {
                "mp4_video_format"
            } else {
                "hls_video_format"
            }
            .into(),
        );
    }
    // AAC and MP3 are the portable MPEG-TS formats. AC-3 and E-AC-3
    // can also be copied for clients that declare receiver passthrough.
    let hls_passthrough =
        !fragmented && passthrough && matches!(ac, "ac3" | "eac3") && max_kbps.is_none();
    let mut copy_audio = direct
        || audio.is_none()
        || hls_passthrough
        || (audio_compatible && matches!(ac, "aac" | "mp3") && !limit_rate);
    if fragmented
        && audio.is_some()
        && p.direct_formats.as_ref().is_some_and(|formats| {
            let video = if copies_modern && !transcode {
                vc
            } else {
                "h264"
            };
            !formats.contains(&format!("mp4/{video}/{ac}"))
        })
    {
        copy_audio = false;
    }
    if !direct && video.is_some() && !copy_audio && max_kbps.is_some() && !transcode {
        transcode = true;
        reasons.push("bitrate".into());
    }
    if transcode
        && audio.is_some()
        && !hls_passthrough
        && (audio_supports("aac") || max_kbps.is_some())
    {
        copy_audio = false;
    }
    if (transcode && !video_supports("h264"))
        || (!copy_audio && (!audio_supports("aac") || p.bit_perfect))
    {
        return Err("no_compatible_output");
    }
    if fragmented && let Some(formats) = &p.direct_formats {
        let output_audio = match audio {
            None => "",
            Some(_) if copy_audio => ac,
            Some(_) => "aac",
        };
        let output_video = if transcode { "h264" } else { vc };
        if video.is_some() && !formats.contains(&format!("mp4/{output_video}/{output_audio}")) {
            return Err("no_compatible_output");
        }
    }
    // The other profiles convert from their PQ or HLG base layer. Profile 5 has
    // no such layer: it needs an FFmpeg that applies the Dolby Vision data.
    let reshape = transcode && dolby == Some(5);
    if reshape && crate::accelerator::reshaper().is_none() {
        return Err("dolby_vision_profile_5");
    }
    if transcode
        && !reshape
        && dolby.is_some_and(|profile| match profile {
            7 => transfer != "smpte2084",
            8 => !pq_or_hlg,
            _ => true,
        })
    {
        return Err("unsupported_dolby_vision");
    }
    if transcode && video.is_some() && !limits.may_convert_video {
        return Err("conversion_not_allowed");
    }
    let action = if direct {
        Action::Direct
    } else if transcode {
        Action::Transcode
    } else if copy_audio {
        Action::Remux
    } else {
        Action::ConvertAudio
    };

    // Reserve room in a requested bandwidth limit for the transport stream.
    let cap = max_kbps.map(|n| (n - 16) * 8 / 9);
    let network_height = match cap {
        Some(0..=440) => 240,
        Some(441..=850) => 360,
        Some(851..=1600) => 480,
        Some(1601..=3000) => 720,
        Some(3001..=6000) => 1080,
        _ => 2160,
    };
    let (mut width_cap, mut height_cap) = if hdr && transcode {
        (1920, 1080)
    } else {
        (3840, 2160)
    };
    if manual.is_some() && portrait {
        std::mem::swap(&mut width_cap, &mut height_cap);
    }
    if manual.is_none() {
        height_cap = height_cap.min(network_height);
    }
    let scale = (f64::from(max_width.unwrap_or(width_cap).min(width_cap))
        / f64::from(width.max(1)))
    .min(f64::from(max_height.unwrap_or(height_cap).min(height_cap)) / f64::from(height.max(1)))
    .min(1.0);
    let target_height = if height > 0 {
        even((f64::from(height) * scale).floor() as u32)
    } else {
        0
    };
    let target_width = if width > 0 {
        even((f64::from(width) * scale).floor() as u32)
    } else {
        0
    };
    let rate_target = if manual.is_some() {
        // A preset can carry across parts. Bound its encoder rate by the
        // size actually delivered when the new source is smaller.
        let long = target_width.max(target_height);
        let short = target_width.min(target_height);
        let kbps = QUALITY_PRESETS
            .iter()
            .find(|&&(_, _, w, h, _)| long >= w || short >= h)
            .unwrap_or(&QUALITY_PRESETS[QUALITY_PRESETS.len() - 1])
            .4;
        (kbps - 16) * 8 / 9
    } else {
        default_rate(target_height)
    };
    let budget = rate_target.min(cap.unwrap_or(u32::MAX));
    let copied = !direct && !transcode && video.is_some();
    let dolby_strip = base_layer && copied;
    let mut plan = Plan {
        copy: CopyHints {
            dolby_strip,
            audio_codec: audio.map(|a| {
                let name = match (copy_audio, ac) {
                    (true, "mp3") => "mp4a.40.34",
                    (true, "ac3") => "ac-3",
                    (true, "eac3") => "ec-3",
                    (true, _) => match text(&a["profile"]) {
                        "HE-AAC" => "mp4a.40.5",
                        "HE-AACv2" => "mp4a.40.29",
                        _ => "mp4a.40.2",
                    },
                    (false, _) => "mp4a.40.2",
                };
                name.to_owned()
            }),
            source_kbps: kbps,
            missing_colors: video.filter(|_| !hdr).and_then(missing_colors),
            origin_us: 0,
        },
        quality: p.quality,
        quality_options: Vec::new(),
        source_dynamic_range,
        output: Some(PlaybackOutput {
            dynamic_range: if hdr && transcode {
                Some(DynamicRange::Sdr)
            } else if base_layer && !p.dolby_vision {
                Some(DynamicRange::Hdr10)
            } else {
                source_dynamic_range
            },
            container: if direct {
                container
            } else if fragmented {
                "fmp4"
            } else if copied
                && (modern_codec(vc)
                    || matches!(p.preset, Preset::Native) && fragment_source(container))
            {
                "mp4"
            } else {
                "mpegts"
            }
            .into(),
            video_codec: video.map(|_| vc.to_owned()),
            audio_codec: audio.map(|_| if copy_audio { ac } else { "aac" }.to_owned()),
            width: positive(&v["width"]),
            height: positive(&v["height"]),
            channels: audio.map(|_| {
                if copy_audio {
                    channels
                } else {
                    channels.min(max_channels).clamp(1, 2)
                }
            }),
            kbps: match action {
                Action::Direct => kbps,
                Action::ConvertAudio if video.is_none() => Some(budget),
                _ => None,
            },
        }),
        action,
        stream_start_ms: if fragmented { p.stream_start_ms } else { 0 },
        reasons,
        duration_ms: (duration * 1000.).round() as u64,
        video: video.map(|s| number(&s["index"])),
        audio: audio.map(|s| number(&s["index"])),
        subtitle: sub.map(|s| number(&s["index"])),
        subtitle_vtt,
        subtitle_delivery: p.subtitle_delivery,
        external_subtitle: p.external_subtitle.clone(),
        container: container.into(),
        video_codec: vc.into(),
        audio_codec: ac.into(),
        copy_audio,
        audio_sample_rate: if copy_audio || (video.is_some() && p.max_sample_rate.is_none()) {
            None
        } else {
            let limit = p.max_sample_rate.unwrap_or(96000).min(hz.unwrap_or(48000));
            [
                96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            ]
            .into_iter()
            .find(|rate| *rate <= limit)
        },
        passthrough: copy_audio && (direct && passthrough || hls_passthrough),
        width: target_width,
        height: target_height,
        kbps: budget,
        channels: channels.min(max_channels).clamp(1, 2),
        tone_map: hdr && transcode,
        client_tone_mapping: local_map && direct,
        deinterlace,
        burn_subtitle,
        workload: format!(
            "video/{vc}/{pixel}/{width}x{height}/{transfer}/{}/deinterlace={deinterlace}/tone={}/sub={}/{ac}/{channels}ch{}",
            text(&v["avg_frame_rate"]),
            hdr && transcode,
            sub.filter(|_| burn_subtitle)
                .map_or("off", |s| text(&s["codec_name"])),
            if reshape { RESHAPED } else { "" }
        ),
        adaptive: p.adaptive && !fragmented && p.quality == Quality::Auto,
        renditions: Vec::new(),
    };
    if transcode {
        if height < 2 {
            return Err("unknown_video_size");
        }
        if budget < 256 {
            return Err("bitrate_too_low");
        }
        plan.transcode();
    }
    Ok(plan)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// What an account without limits gets.
    fn decide(probe: &Value, p: &Profile, extension: &str) -> Result<Plan, &'static str> {
        super::decide(probe, p, extension, &Limits::NONE)
    }

    #[test]
    fn missing_colors_follow_the_tags_and_then_the_size() {
        let named = |width: u32, height: u32, space: &str, range: &str| {
            missing_colors(&serde_json::json!({
                "pix_fmt":"yuv420p","width":width,"height":height,
                "color_space":space,"color_range":range}))
        };
        let all = |name: &str| {
            Some(format!(
                "setparams=colorspace={name}:color_primaries={name}:color_trc={name}:range=tv"
            ))
        };
        assert_eq!(named(1920, 1080, "unknown", ""), all("bt709"));
        assert_eq!(named(1280, 536, "", ""), all("bt709"));
        assert_eq!(named(720, 576, "", ""), all("smpte170m"));
        assert_eq!(
            named(1920, 1080, "bt470bg", "pc").unwrap(),
            "setparams=color_primaries=smpte170m:color_trc=smpte170m"
        );
        assert_eq!(named(3840, 2160, "bt2020nc", ""), None);
        let mut complete = serde_json::json!({
            "pix_fmt":"yuv420p","width":640,"height":360,"color_range":"tv",
            "color_space":"bt709","color_primaries":"bt709","color_transfer":"bt709"});
        assert_eq!(missing_colors(&complete), None);
        complete["pix_fmt"] = "gbrp".into();
        complete["color_space"] = "unknown".into();
        assert_eq!(missing_colors(&complete), None);
    }

    #[test]
    fn account_limits_lower_the_quality_or_refuse_it() {
        let probe = serde_json::json!({
            "format":{"format_name":"matroska,webm","duration":"60","bit_rate":"9000000"},
            "streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p",
                 "width":1920,"height":1080},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2}]});
        let player = Profile::default();
        let limits = Limits {
            max_video_height: Some(720),
            ..Limits::NONE
        };
        let plan = super::decide(&probe, &player, "mkv", &limits).unwrap();
        assert_eq!(plan.action, Action::Transcode);
        assert_eq!((plan.width, plan.height), (1280, 720));
        let fixed = Limits {
            may_convert_video: false,
            ..limits
        };
        assert_eq!(
            super::decide(&probe, &player, "mkv", &fixed).unwrap_err(),
            "conversion_not_allowed"
        );
        let original = Profile {
            quality: Quality::Original,
            ..Profile::default()
        };
        // This player cannot take Matroska as it is, with or without a limit.
        assert_eq!(
            super::decide(&probe, &original, "mkv", &limits).unwrap_err(),
            "quality_unavailable"
        );
        let mut direct = probe.clone();
        direct["format"]["format_name"] = "mov,mp4,m4a,3gp,3g2,mj2".into();
        assert_eq!(
            super::decide(&direct, &original, "mp4", &limits).unwrap_err(),
            "quality_not_allowed"
        );
    }
    use serde_json::json;
    #[test]
    fn use_cheapest_compatible_path() {
        let mut probe = json!({"format":{"format_name":"mov,mp4","duration":"181","bit_rate":"4500000"},"streams":[
            {"codec_type":"video","index":0,"codec_name":"h264","height":1080,"pix_fmt":"yuv420p"},
            {"codec_type":"audio","index":1,"codec_name":"aac","channels":2}]});
        let p = Profile::default();
        assert_eq!(decide(&probe, &p, "mkv").unwrap().action, Action::Direct);
        probe["format"]["format_name"] = json!("matroska,webm");
        assert_eq!(decide(&probe, &p, "mkv").unwrap().action, Action::Remux);
        probe["streams"][1]["codec_name"] = json!("dts");
        assert_eq!(
            decide(&probe, &p, "mkv").unwrap().action,
            Action::ConvertAudio
        );
        probe["streams"][0]["color_transfer"] = json!("smpte2084");
        let plan = decide(&probe, &p, "mkv").unwrap();
        assert!(plan.tone_map && plan.action == Action::Transcode && !plan.copy_audio);
        assert!(
            decide(
                &probe,
                &Profile {
                    audio_stream: Some(0),
                    ..p
                },
                "mkv"
            )
            .is_err()
        );
    }

    #[test]
    fn preserve_hdr_only_for_a_compatible_direct_player() {
        let probe = json!({"format":{"format_name":"mov,mp4","duration":"22","bit_rate":"10000000"},"streams":[
            {"codec_type":"video","index":0,"codec_name":"hevc","width":3840,"height":2160,
             "pix_fmt":"yuv420p10le","color_transfer":"smpte2084"}]});
        let native: Profile =
            serde_json::from_value(json!({"preset": "native", "hdr": true})).unwrap();
        let direct = decide(&probe, &native, "mp4").unwrap();
        assert_eq!(direct.action, Action::Direct);
        assert!(!direct.tone_map);
        let client = Profile {
            hdr: false,
            client_tone_mapping: true,
            ..native.clone()
        };
        let local = decide(&probe, &client, "mp4").unwrap();
        assert_eq!(local.action, Action::Direct);
        assert!(local.client_tone_mapping && !local.tone_map);
        for fallback in [
            Profile {
                max_width: Some(1280),
                ..client.clone()
            },
            Profile {
                ten_bit: Some(false),
                ..client.clone()
            },
            Profile {
                preset: Preset::Portable,
                ..client
            },
        ] {
            let plan = decide(&probe, &fallback, "mp4").unwrap();
            assert!(plan.tone_map && !plan.client_tone_mapping);
            assert_eq!(plan.action, Action::Transcode);
        }
        let mapped = decide(
            &probe,
            &Profile {
                max_width: Some(1920),
                max_kbps: Some(4000),
                adaptive: true,
                ..native
            },
            "mp4",
        )
        .unwrap();
        assert!(mapped.tone_map);
        assert_eq!(mapped.action, Action::Transcode);
        assert_eq!(mapped.renditions.len(), 3);
        assert!(
            mapped
                .renditions
                .iter()
                .all(|r| r.width <= 1920 && r.bandwidth() <= 4_000_000)
        );
    }

    #[test]
    fn remux_compatible_audio_without_requiring_aac() {
        let probe = json!({"format":{"format_name":"matroska","duration":"22","bit_rate":"128000"},
            "streams":[{"codec_type":"audio","index":0,"codec_name":"mp3","channels":2}]});
        let profile: Profile = serde_json::from_value(json!({"audio_codecs": ["mp3"]})).unwrap();
        assert_eq!(
            decide(&probe, &profile, "mkv").unwrap().action,
            Action::Remux
        );
        let limited = Profile {
            max_kbps: Some(100),
            ..profile
        };
        assert_eq!(
            decide(&probe, &limited, "mkv").unwrap_err(),
            "no_compatible_output"
        );
    }

    #[test]
    fn plans_text_and_bitmap_differently_for_direct_and_hls() {
        let probe = json!({"format":{"format_name":"matroska","duration":"12"},
        "streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":1280,"height":720},
            {"index":1,"codec_type":"subtitle","codec_name":"ass"},
            {"index":2,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"}
        ]});
        let make = |params| {
            decide(
                &probe,
                &serde_json::from_value::<Profile>(params).unwrap(),
                "mkv",
            )
            .unwrap()
        };
        let direct_web =
            make(json!({"containers":["mkv"],"subtitle_codecs":[],"subtitle_stream":1}));
        assert_eq!(direct_web.action, Action::Direct);
        assert!(direct_web.subtitle_vtt && !direct_web.burn_subtitle);
        let native = make(json!({"preset":"native","subtitle_stream":2}));
        assert_eq!(native.action, Action::Direct);
        assert!(!native.subtitle_vtt && !native.burn_subtitle);
        let native_hls = make(json!({"preset":"native","containers":["mp4"],"subtitle_stream":2}));
        assert_eq!(native_hls.action, Action::Transcode);
        assert!(native_hls.burn_subtitle && !native_hls.subtitle_vtt);
        let native_text_hls =
            make(json!({"preset":"native","containers":["mp4"],"subtitle_stream":1}));
        assert_eq!(native_text_hls.action, Action::Remux);
        assert!(native_text_hls.subtitle_vtt);
    }

    #[test]
    fn passes_declared_receiver_codecs_within_channel_limits() {
        let probe = json!({"format":{"format_name":"matroska","duration":"12"},
            "streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1280,"height":720},
                       {"index":1,"codec_type":"audio","codec_name":"ac3","channels":6}]});
        let make = |params| {
            decide(
                &probe,
                &serde_json::from_value::<Profile>(params).unwrap(),
                "mkv",
            )
            .unwrap()
        };
        let direct = make(json!({"preset":"native","audio_codecs":["aac"],"passthrough":["ac3"]}));
        assert_eq!(direct.action, Action::Direct);
        assert!(direct.passthrough);
        let copy = make(
            json!({"preset":"native","audio_codecs":["aac"],"passthrough":["ac3"],"containers":["mp4"]}),
        );
        assert_eq!(copy.action, Action::Remux);
        assert!(copy.passthrough);
        let convert = make(
            json!({"preset":"native","max_channels":2,"audio_codecs":["aac"],"passthrough":["ac3"]}),
        );
        assert_eq!(convert.action, Action::ConvertAudio);
        assert!(!convert.passthrough);
    }

    fn film(codec: &str, container: &str, audio: &str) -> Value {
        json!({"format":{"format_name":container,"duration":"60","bit_rate":"5000000"},"streams":[
            {"index":0,"codec_type":"video","codec_name":codec,"width":1920,"height":1080,"level":120,
             "pix_fmt":"yuv420p","color_transfer":"bt709"},
            {"index":1,"codec_type":"audio","codec_name":audio,"channels":6,"sample_rate":"48000"},
            {"index":2,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"}]})
    }

    fn for_app(probe: &Value, player: &AppPlayer, limits: &Limits) -> Result<Plan, &'static str> {
        let profile = Profile::of_app(player, probe, "mkv", limits);
        super::decide(probe, &profile, "mkv", limits)
    }

    #[test]
    fn an_app_gets_the_file_or_what_fits() {
        let made = |plan: &Plan| {
            let output = plan.output.clone().unwrap();
            (
                plan.action,
                output.container,
                output.video_codec.unwrap(),
                output.audio_codec.unwrap(),
            )
        };
        let names =
            |a: Action, b: &str, c: &str, d: &str| (a, b.to_owned(), c.to_owned(), d.to_owned());
        let direct = AppPlayer {
            direct: true,
            ..AppPlayer::default()
        };
        let odd = film("wmv3", "asf", "wmav2");
        assert_eq!(
            for_app(&odd, &direct, &Limits::NONE).unwrap().action,
            Action::Direct
        );
        let h264 = film("h264", "matroska", "ac3");
        let hevc = film("hevc", "matroska", "aac");
        let copy = AppPlayer {
            copy_video: true,
            copy_audio: true,
            ..AppPlayer::default()
        };
        let mp4 = AppPlayer {
            mp4: true,
            ..copy.clone()
        };
        for (probe, player, wanted) in [
            (&h264, &copy, names(Action::Remux, "mpegts", "h264", "ac3")),
            (
                &h264,
                &AppPlayer {
                    copy_audio: false,
                    ..copy.clone()
                },
                names(Action::ConvertAudio, "mpegts", "h264", "aac"),
            ),
            (
                &hevc,
                &copy,
                names(Action::Transcode, "mpegts", "h264", "aac"),
            ),
            (&hevc, &mp4, names(Action::Remux, "mp4", "hevc", "aac")),
            (
                &h264,
                &AppPlayer::default(),
                names(Action::Transcode, "mpegts", "h264", "aac"),
            ),
            (
                &h264,
                &AppPlayer {
                    burn: Some(2),
                    ..copy.clone()
                },
                names(Action::Transcode, "mpegts", "h264", "ac3"),
            ),
        ] {
            assert_eq!(
                made(&for_app(probe, player, &Limits::NONE).unwrap()),
                wanted
            );
        }
        let small = AppPlayer {
            max_kbps: Some(1500),
            ..copy.clone()
        };
        let plan = for_app(&h264, &small, &Limits::NONE).unwrap();
        assert!(plan.action == Action::Transcode && plan.height <= 480 && plan.kbps < 1500);
    }

    #[test]
    fn the_limits_of_what_is_made_do_not_count_for_a_copy() {
        let hevc = film("hevc", "matroska", "eac3");
        let copy = AppPlayer {
            copy_video: true,
            mp4: true,
            max_width: Some(1280),
            max_channels: Some(1),
            ..AppPlayer::default()
        };
        let plan = for_app(&hevc, &copy, &Limits::NONE).unwrap();
        assert_eq!(plan.action, Action::ConvertAudio);
        assert_eq!(plan.output.unwrap().channels, Some(1));
        let made = AppPlayer {
            copy_video: false,
            ..copy
        };
        let plan = for_app(&hevc, &made, &Limits::NONE).unwrap();
        assert_eq!((plan.action, plan.width), (Action::Transcode, 1280));
    }

    #[test]
    fn an_app_stays_within_the_limits_of_the_account() {
        let h264 = film("h264", "matroska", "aac");
        let direct = AppPlayer {
            direct: true,
            ..AppPlayer::default()
        };
        let mut limits = Limits {
            max_video_height: Some(480),
            ..Limits::NONE
        };
        let plan = for_app(&h264, &direct, &limits).unwrap();
        assert!(plan.action == Action::Transcode && plan.height == 480);
        limits.may_convert_video = false;
        assert_eq!(
            for_app(&h264, &direct, &limits).unwrap_err(),
            "conversion_not_allowed"
        );
    }

    #[test]
    fn an_app_that_shows_no_hdr_gets_none() {
        let mut hdr = film("hevc", "matroska", "aac");
        hdr["streams"][0]["color_transfer"] = json!("smpte2084");
        hdr["streams"][0]["color_primaries"] = json!("bt2020");
        hdr["streams"][0]["pix_fmt"] = json!("yuv420p10le");
        let copy = AppPlayer {
            copy_video: true,
            copy_audio: true,
            mp4: true,
            ..AppPlayer::default()
        };
        let plan = for_app(&hdr, &copy, &Limits::NONE).unwrap();
        assert!(plan.action == Action::Transcode && plan.tone_map);
        let shows = AppPlayer { hdr: true, ..copy };
        assert_eq!(
            for_app(&hdr, &shows, &Limits::NONE).unwrap().action,
            Action::Remux
        );
        // Without a picture for other screens, Dolby Vision is never only copied.
        hdr["streams"][0]["side_data_list"] = json!([{"dv_profile": 5}]);
        let plan = for_app(&hdr, &shows, &Limits::NONE);
        assert!(plan.is_err() || plan.unwrap().action == Action::Transcode);
    }

    #[test]
    fn a_device_gets_only_what_it_can_play() {
        let file = |video: Value, sound: &str| {
            json!({"format": {"format_name": "matroska,webm", "duration": "60", "bit_rate": "4000000"},
                "streams": [video, {"index": 1, "codec_type": "audio", "codec_name": sound, "channels": 6}]})
        };
        let picture = |codec: &str, pixel: &str, transfer: &str, height: u32| {
            json!({"index": 0, "codec_type": "video", "codec_name": codec, "pix_fmt": pixel,
                "color_transfer": transfer, "width": height * 16 / 9, "height": height, "level": 120})
        };
        let av1 = file(picture("av1", "yuv420p", "bt709", 1080), "aac");
        let hdr = file(picture("hevc", "yuv420p10le", "smpte2084", 2160), "truehd");
        let no = Some(false);
        let none = Abilities::default();
        let made = |probe: &Value, device: Abilities, limits: &Limits| {
            let own = Profile {
                preset: Preset::Native,
                hdr: true,
                device,
                ..Profile::default()
            };
            super::decide(probe, &own, "mkv", limits).unwrap()
        };
        for (probe, device, reason) in [
            (&av1, none, ""),
            (&av1, Abilities { hevc: no, ..none }, ""),
            (&av1, Abilities { av1: no, ..none }, "device_video_codec"),
            (
                &av1,
                Abilities {
                    max_height: Some(720),
                    ..none
                },
                "resolution",
            ),
            (&hdr, none, ""),
            (&hdr, Abilities { hdr: no, ..none }, "device_hdr"),
            (
                &hdr,
                Abilities {
                    ten_bit: no,
                    ..none
                },
                "device_bit_depth",
            ),
        ] {
            let plan = made(probe, device, &Limits::NONE);
            let converted = plan.action == Action::Transcode;
            assert_eq!(converted, !reason.is_empty(), "{device:?}");
            assert_eq!(plan.reasons.first().map_or("", String::as_str), reason);
            assert_eq!(plan.tone_map, converted && probe == &hdr);
        }
        let quiet = made(&hdr, Abilities { truehd: no, ..none }, &Limits::NONE);
        assert!(quiet.action != Action::Direct && !quiet.copy_audio);
        assert_eq!(quiet.reasons, ["audio_codec"]);
        // Nobody converts for this account, so the file is worth a try.
        let fixed = Limits {
            may_convert_video: false,
            ..Limits::NONE
        };
        let kept = made(&av1, Abilities { av1: no, ..none }, &fixed);
        assert!(kept.action == Action::Direct);
    }
}
