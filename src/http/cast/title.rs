//! What a device gets to play: the formats that it reads, and the message
//! that loads a title.
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The formats of the audio devices, which all of them read.
pub(super) fn song_profile() -> Value {
    json!({
        "preset": "portable", "hls": false, "max_channels": 2,
        "max_sample_rate": 96_000, "max_bit_depth": 24,
        "containers": ["mp4", "mp3", "flac", "ogg", "wav"],
        "audio_codecs": ["aac", "mp3", "flac", "vorbis", "opus", "pcm_s16le", "pcm_s24le"],
    })
}

/// Every model with a screen shows H.264 up to 1080p. Those for 4K show HEVC
/// and HDR too, and say so in their name.
pub(super) fn film_profile(model: &str) -> Value {
    let model = model.to_lowercase();
    let large = ["ultra", "google tv", "4k", "uhd", "bravia"];
    let mut profile = json!({
        "preset": "portable", "hls": true, "max_channels": 2,
        "containers": ["mp4"], "video_codecs": ["h264"], "audio_codecs": ["aac", "mp3"],
        "max_width": 1920, "max_height": 1080,
        "video_limits": [{"codec": "h264", "max_level": 41, "bit_depth": 8}],
    });
    if large.iter().any(|name| model.contains(name)) {
        profile["video_codecs"] = json!(["h264", "hevc"]);
        profile["max_width"] = 3840.into();
        profile["max_height"] = 2160.into();
        profile["hdr"] = true.into();
        profile["ten_bit"] = true.into();
        profile["video_limits"] = json!([
            {"codec": "h264", "max_level": 42, "bit_depth": 8},
            {"codec": "hevc", "max_level": 153, "bit_depth": 10},
        ]);
    }
    profile
}

/// A title on a device.
pub(super) struct Title {
    pub(super) film: bool,
    pub(super) item: Uuid,
    pub(super) file: Uuid,
    /// The stream that the ticket opens.
    pub(super) playback: Uuid,
    /// Where this file begins in a film of several files.
    pub(super) start_ms: u64,
    /// Of the whole title.
    pub(super) duration_ms: Option<u64>,
    /// The ID of the play in the history.
    pub(super) play: Uuid,
    pub(super) started: DateTime<Utc>,
    /// In the file.
    pub(super) position_ms: u64,
    pub(super) at: Instant,
    pub(super) sounds: bool,
    pub(super) paused: bool,
    /// Time really played.
    pub(super) listened: Duration,
    pub(super) next: Option<Uuid>,
    pub(super) previous: Option<Uuid>,
    /// It failed once and was loaded again.
    pub(super) again: bool,
}

fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

impl Title {
    fn new(film: bool, item: Uuid, answer: &Value) -> Option<Self> {
        let file = id(&answer["file_id"])?;
        Some(Self::known(
            film,
            item,
            file,
            id(&answer["playback"]["id"])?,
        ))
    }

    pub(super) fn known(film: bool, item: Uuid, file: Uuid, playback: Uuid) -> Self {
        Self {
            film,
            item,
            file,
            playback,
            start_ms: 0,
            duration_ms: None,
            play: Uuid::now_v7(),
            started: Utc::now(),
            position_ms: 0,
            at: Instant::now(),
            sounds: false,
            paused: false,
            listened: Duration::ZERO,
            next: None,
            previous: None,
            again: false,
        }
    }

    /// From an answer of `POST /v1/play/audio`.
    pub(super) fn song(answer: &Value) -> Option<Self> {
        let mut title = Self::new(false, id(&answer["member"])?, answer)?;
        title.duration_ms = answer["playback"]["plan"]["duration_ms"].as_u64();
        title.position_ms = answer["position_ms"].as_u64().unwrap_or_default();
        title.next = id(&answer["next_id"]);
        title.previous = id(&answer["previous_id"]);
        Some(title)
    }

    /// From an answer of `POST /v1/play`, or of the step to another episode.
    pub(super) fn film(answer: &Value) -> Option<Self> {
        let mut title = Self::new(true, id(&answer["item"]["id"])?, answer)?;
        let part = answer["part_index"].as_u64().unwrap_or_default() as usize;
        title.start_ms = answer["parts"][part]["start_ms"].as_u64().unwrap_or(0);
        title.duration_ms = answer["duration_ms"].as_u64();
        title.position_ms = answer["part_position_ms"].as_u64().unwrap_or_default();
        Some(title)
    }

    /// The place in the file now.
    pub(super) fn now_ms(&self) -> u64 {
        let moved = if self.sounds {
            self.at.elapsed().as_millis() as u64
        } else {
            0
        };
        self.position_ms + moved
    }

    /// The device said where it is.
    pub(super) fn heard(&mut self, position_ms: u64, sounds: bool, paused: bool) {
        if self.sounds {
            self.listened += self.at.elapsed();
        }
        (self.position_ms, self.sounds, self.paused) = (position_ms, sounds, paused);
        self.at = Instant::now();
    }

    /// Whether an address that a device plays belongs to this title.
    pub(super) fn is_at(&self, address: &str) -> bool {
        address.contains(&self.playback.to_string())
    }
}

/// The message that loads what the server answered. `base` is the address of
/// the server for the device.
pub(super) fn load(title: &Title, answer: &Value, base: &str, picture: Option<String>) -> Value {
    let playback = &answer["playback"];
    let plan = &playback["plan"];
    let path = playback["url"].as_str().unwrap_or_default();
    let stream = path.split('?').next().unwrap_or_default();
    let hls = stream.ends_with(".m3u8");
    let codec = answer["quality"]["delivered"]["codec"].as_str();
    let kind = if hls {
        "application/x-mpegURL"
    } else if title.film {
        "video/mp4"
    } else {
        match codec.unwrap_or_default() {
            "flac" => "audio/flac",
            "mp3" => "audio/mpeg",
            "vorbis" | "opus" => "audio/ogg",
            codec if codec.starts_with("pcm") => "audio/wav",
            _ => "audio/mp4",
        }
    };
    let item = &answer["item"];
    let images: Vec<Value> = picture
        .into_iter()
        .map(|path| json!({"url": format!("{base}{path}")}))
        .collect();
    let about = if !title.film {
        json!({"metadataType": 3, "title": item["title"], "artist": item["creator"],
            "albumName": item["parent_title"], "images": images})
    } else if item["kind"] == "episode" {
        json!({"metadataType": 2, "title": item["title"], "seriesTitle": item["series_title"],
            "season": item["season"], "episode": item["number"], "images": images})
    } else {
        json!({"metadataType": 1, "title": item["title"], "images": images})
    };
    // The ID in the address says later whether this title is still there.
    let mut media = json!({
        "contentId": format!("{base}{path}&play={}", title.playback),
        "contentType": kind,
        "streamType": "BUFFERED",
        "metadata": about,
    });
    if hls && plan["output"]["container"] == "mp4" {
        media["hlsSegmentFormat"] = "fmp4".into();
        media["hlsVideoSegmentFormat"] = "fmp4".into();
    }
    let mut load = json!({
        "type": "LOAD", "autoplay": true,
        "currentTime": title.position_ms as f64 / 1000.0,
    });
    if let Some(subtitle) = playback["subtitle_url"].as_str() {
        media["tracks"] = json!([{"trackId": 1, "type": "TEXT", "subtype": "SUBTITLES",
            "trackContentId": format!("{base}{subtitle}"), "trackContentType": "text/vtt",
            "name": "Heya"}]);
        load["activeTrackIds"] = json!([1]);
    }
    load["media"] = media;
    load
}
