//! What a device gets to play: the formats that it reads, and the message
//! that loads a title.
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::{Tracks, stream::Song};

/// The formats of the audio devices, which all of them read.
pub(super) fn song_profile() -> Value {
    json!({
        "preset": "portable", "hls": false, "max_channels": 2,
        "max_sample_rate": 96_000, "max_bit_depth": 24,
        "containers": ["mp4", "mp3", "flac", "ogg", "wav"],
        "audio_codecs": ["aac", "mp3", "flac", "vorbis", "opus", "pcm_s16le", "pcm_s24le"],
    })
}

/// What the server reads for a stream of its own: every file as it is.
pub(super) fn stream_profile() -> Value {
    json!({"preset": "native", "hls": false, "max_channels": 32})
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
    /// What a person asked for, until the device says that it did it.
    pub(super) pause: Option<bool>,
    /// Time really played.
    pub(super) listened: Duration,
    pub(super) next: Option<Uuid>,
    pub(super) previous: Option<Uuid>,
    /// How loud the page plays it, from 0 to 1.
    pub(super) level: f64,
    pub(super) tracks: Option<Tracks>,
    /// It failed once and was loaded again.
    pub(super) again: bool,
    /// What opens its playback.
    pub(super) ticket: String,
    /// The queue ends soon after it.
    pub(super) near_end: bool,
    /// What a stream says about itself, to load it again.
    pub(super) shown: Value,
    /// What it is, for a speaker with a screen.
    pub(super) about: Value,
    /// As the mixer needs it, for a song in a stream.
    pub(super) song: Option<Song>,
    /// Its key in the stream, or 0.
    pub(super) key: u64,
    /// Where in the stream it began.
    pub(super) stream_ms: Option<i64>,
}

fn id(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

/// The tracks that an answer about a film marks as selected.
pub(super) fn tracks(file_id: Uuid, answer: &Value) -> Tracks {
    let selected = |kind: &str| {
        let all = answer[kind].as_array()?;
        let track = all.iter().find(|track| track["selected"] == true)?;
        i32::try_from(track["id"].as_i64()?).ok()
    };
    Tracks {
        file_id,
        audio_track: selected("audio_tracks"),
        subtitle_track: selected("subtitle_tracks"),
    }
}

/// How an account wants its songs leveled.
pub(super) struct Leveling {
    pub(super) mode: String,
    /// In LUFS.
    pub(super) target: f64,
}

/// The level of the server's own gain, in LUFS.
const SERVER_LUFS: f64 = -18.0;

/// The gain of a song in dB, as in the app: `loudnessGain` in its `api/music.ts`.
/// A known peak limits it.
pub(super) fn gain(loudness: &Value, leveling: &Leveling) -> Option<f64> {
    let own = loudness["gain_db"].as_f64()?;
    // The server's choice is already the automatic one at its own level.
    if leveling.mode == "auto" && leveling.target == SERVER_LUFS {
        return Some(own);
    }
    let tagged = |level: &Value| {
        let r128 = || level["r128_gain_db"].as_f64().map(|gain| gain + 5.0);
        level["replay_gain_db"].as_f64().or_else(r128)
    };
    let (track, album) = (&loudness["track"], &loudness["album"]);
    let by_album = match leveling.mode.as_str() {
        "album" => true,
        "track" => false,
        _ => loudness["mode"] == "album",
    };
    let by_album = tagged(album).filter(|_| by_album);
    let measured = &loudness["measured"];
    let (db, limit) = if let Some(gain) = by_album.or_else(|| tagged(track)) {
        let of_track = track["peak"].as_f64();
        let peak = match by_album {
            Some(_) => album["peak"].as_f64().or(of_track),
            None => of_track,
        };
        let limit = peak.filter(|peak| *peak > 0.0);
        let limit = limit.map_or(gain.max(0.0), |peak| -20.0 * peak.log10());
        (gain + leveling.target - SERVER_LUFS, limit)
    } else if let Some(lufs) = measured["integrated_lufs"].as_f64() {
        let peak = measured["true_peak_dbtp"].as_f64().unwrap_or_default();
        (leveling.target - lufs, -peak)
    } else {
        return Some(own);
    };
    Some(db.min(limit).clamp(-96.0, 60.0))
}

/// How loud the page plays a song, as part of full volume. It cannot make one
/// louder than it is.
pub(super) fn level(loudness: &Value, leveling: &Leveling) -> f64 {
    gain(loudness, leveling).map_or(1.0, |db| 10_f64.powf(db.min(0.0) / 20.0))
}

impl Title {
    fn new(film: bool, item: Uuid, answer: &Value) -> Option<Self> {
        let file = id(&answer["file_id"])?;
        let mut title = Self::known(film, item, file, id(&answer["playback"]["id"])?);
        let url = answer["playback"]["url"].as_str().unwrap_or_default();
        let ticket = url.split_once("ticket=").unwrap_or_default().1;
        title.ticket = ticket.split('&').next().unwrap_or_default().to_owned();
        Some(title)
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
            pause: None,
            listened: Duration::ZERO,
            next: None,
            previous: None,
            level: 1.0,
            tracks: None,
            again: false,
            ticket: String::new(),
            near_end: false,
            shown: Value::Null,
            about: Value::Null,
            song: None,
            key: 0,
            stream_ms: None,
        }
    }

    /// From an answer of `POST /v1/play/audio`.
    pub(super) fn song(answer: &Value) -> Option<Self> {
        let mut title = Self::new(false, id(&answer["member"])?, answer)?;
        title.duration_ms = answer["playback"]["plan"]["duration_ms"].as_u64();
        title.position_ms = answer["position_ms"].as_u64().unwrap_or_default();
        title.next = id(&answer["next_id"]);
        title.previous = id(&answer["previous_id"]);
        let (index, total) = (answer["index"].as_u64(), answer["total"].as_u64());
        title.near_end = index.zip(total).is_some_and(|(i, n)| i + 3 >= n);
        title.about = answer["item"].clone();
        Some(title)
    }

    /// From an answer of `POST /v1/play`, or of the step to another episode.
    pub(super) fn film(answer: &Value) -> Option<Self> {
        let mut title = Self::new(true, id(&answer["item"]["id"])?, answer)?;
        let part = answer["part_index"].as_u64().unwrap_or_default() as usize;
        title.start_ms = answer["parts"][part]["start_ms"].as_u64().unwrap_or(0);
        title.duration_ms = answer["duration_ms"].as_u64();
        title.position_ms = answer["part_position_ms"].as_u64().unwrap_or_default();
        title.tracks = Some(tracks(title.file, answer));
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
        "type": "LOAD", "autoplay": !title.paused,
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

/// The message that loads a stream of songs. The page shows one text for all of
/// it, so that is the album or nothing in particular.
pub(super) fn load_stream(
    title: &Title,
    answer: &Value,
    address: &str,
    picture: Option<String>,
) -> Value {
    let item = &answer["item"];
    let about = if item["album_playback"] == true {
        json!({"metadataType": 3, "title": item["parent_title"], "artist": item["creator"],
            "albumName": item["parent_title"],
            "images": picture.map(|url| json!({ "url": url })).as_slice()})
    } else {
        json!({"metadataType": 3, "title": "Heya"})
    };
    json!({
        "type": "LOAD", "autoplay": !title.paused, "currentTime": 0,
        "media": {"contentId": address, "contentType": "audio/flac",
            "streamType": "BUFFERED", "metadata": about},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_is_turned_down_and_never_up() {
        let like = |mode: &str, target| Leveling {
            mode: mode.into(),
            target,
        };
        let loud = json!({"mode": "track", "gain_db": -6.0,
            "track": {"replay_gain_db": -6.0}, "album": {"replay_gain_db": -12.0}});
        let near = |level: f64, db: f64| (20.0 * level.log10() - db).abs() < 0.001;
        assert!(near(level(&loud, &like("auto", -18.0)), -6.0));
        assert!(near(level(&loud, &like("album", -18.0)), -12.0));
        assert!(near(level(&loud, &like("track", -14.0)), -2.0));
        assert_eq!(level(&loud, &like("track", -11.0)), 1.0);
        let measured = json!({"mode": "track", "gain_db": -9.0, "track": {}, "album": {},
            "measured": {"integrated_lufs": -9.0, "true_peak_dbtp": -0.5}});
        assert!(near(level(&measured, &like("auto", -20.0)), -11.0));
        // In a stream a quiet song grows, up to its peak.
        let quiet = json!({"mode": "track", "gain_db": 4.0,
            "track": {"replay_gain_db": 4.0, "peak": 0.5}, "album": {}});
        assert_eq!(gain(&quiet, &like("track", -17.0)), Some(5.0));
        assert!((gain(&quiet, &like("track", -11.0)).unwrap() - 6.02).abs() < 0.01);
        assert_eq!(level(&json!({"gain_db": null}), &like("auto", -18.0)), 1.0);
    }
}
