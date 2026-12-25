use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

/// How long a play waits for the measurement of a song that has none. Someone
/// who starts a song must not notice it, the next play has the result.
pub(super) fn patience(preload: bool) -> Duration {
    if preload {
        Duration::from_secs(5)
    } else {
        Duration::from_millis(300)
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Loudness {
    mode: Mode,
    gain_db: Option<f64>,
    /// Whether a known peak constrained the requested normalization gain.
    peak_limited: bool,
    gain_source: Option<&'static str>,
    track: Level,
    album: Level,
    /// The measured level of this song.
    #[serde(skip_serializing_if = "Option::is_none")]
    measured: Option<crate::sonic::Mix>,
    /// The measured level of all songs of its album together.
    #[serde(skip_serializing_if = "Option::is_none")]
    measured_album: Option<crate::sonic::Mix>,
    #[serde(skip)]
    album_playback: bool,
}

impl Loudness {
    pub(super) fn known(&self) -> bool {
        self.gain_db.is_some()
    }

    /// As `fallback`, with what is stored. Nothing is measured.
    pub(super) async fn stored(
        &mut self,
        pool: &sqlx::PgPool,
        file_id: uuid::Uuid,
        stamp: &str,
        probe: &Value,
    ) -> sqlx::Result<()> {
        let measured = crate::sonic::mix_for_file(pool, file_id, stamp).await?;
        let album = crate::sonic::album::level_for_file(pool, file_id).await?;
        self.with_stored(probe, measured, album);
        Ok(())
    }

    /// Stored levels, where the file has one mix that they describe.
    pub(super) fn with_stored(
        &mut self,
        probe: &Value,
        track: Option<crate::sonic::Mix>,
        album: Option<crate::sonic::Mix>,
    ) {
        if one_mix(probe) {
            self.apply(track, album);
        }
    }

    pub(super) fn unity(&mut self) {
        self.gain_db = None;
        self.peak_limited = false;
        self.gain_source = None;
    }

    /// Fill the levels that the tags lack, or state implausibly, from the
    /// stored measurements. An untagged album keeps the proportion of its
    /// songs, because every one of them takes the same album gain.
    pub(super) async fn fallback(
        &mut self,
        pool: &sqlx::PgPool,
        file_id: uuid::Uuid,
        stamp: &str,
        probe: &Value,
        patience: Duration,
    ) -> sqlx::Result<()> {
        // The meter measures the first audio stream. Never transfer its
        // gain to another mix.
        if !one_mix(probe) {
            return Ok(());
        }
        let mut measured = crate::sonic::mix_for_file(pool, file_id, stamp).await?;
        if measured.is_none() && self.track.gain().is_none() {
            use crate::sonic::basics::{Task, prepare};
            // Playback remains usable when the storage or meter is slow. Let
            // the bounded task finish and retain the result for the next play.
            static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            if let Ok(slot) = SLOTS.try_acquire() {
                let (pool, stamp) = (pool.clone(), stamp.to_owned());
                let task = tokio::spawn(async move {
                    let _slot = slot;
                    prepare(&pool, file_id, &stamp, Task::Loudness).await
                });
                if let Ok(Ok(Ok(level))) = tokio::time::timeout(patience, task).await {
                    measured = level;
                }
            }
        }
        let album = crate::sonic::album::level_for_file(pool, file_id).await?;
        self.apply(measured, album);
        Ok(())
    }

    fn apply(&mut self, track: Option<crate::sonic::Mix>, album: Option<crate::sonic::Mix>) {
        self.track.complete(track);
        self.album.complete(album);
        self.measured = track;
        self.measured_album = album;
        self.choose();
    }

    /// Album playback takes the album level when one is known.
    fn choose(&mut self) {
        let (mode, level) = match self.album.gain() {
            Some(_) if self.album_playback => (Mode::Album, &self.album),
            _ => (Mode::Track, &self.track),
        };
        let gain = level.gain();
        let peak = level.peak.or(match mode {
            Mode::Album => self.track.peak,
            Mode::Track => None,
        });
        self.gain_db = gain.map(|db| peak.map_or(db, |p| db.min(-20.0 * p.log10())));
        self.peak_limited = self.gain_db < gain;
        self.gain_source = gain.map(|_| match level.source {
            Some(Source::Measured) => "original_mix",
            _ if level.replay_gain_db.is_some() => "replay_gain",
            _ => "r128",
        });
        self.mode = mode;
    }
}

fn one_mix(probe: &Value) -> bool {
    probe["streams"].as_array().is_some_and(|streams| {
        let audio = streams.iter().filter(|s| s["codec_type"] == "audio");
        audio.count() == 1
    })
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Album,
    Track,
}

#[derive(Default, Serialize, JsonSchema)]
struct Level {
    replay_gain_db: Option<f64>,
    /// Tag gain in dB relative to -23 LUFS.
    r128_gain_db: Option<f64>,
    peak: Option<f64>,
    /// Where the gain came from.
    source: Option<Source>,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "LevelSource")]
enum Source {
    Tag,
    /// The server's own measurement, written as a ReplayGain value.
    Measured,
}

/// A tag this far from the measurement is wrong: ReplayGain 1 and EBU R128
/// disagree by a few dB, not by this much.
const TAG_TOLERANCE_DB: f64 = 10.0;

impl Level {
    fn gain(&self) -> Option<f64> {
        // Match native playback's ReplayGain reference of -18 LUFS.
        self.replay_gain_db
            .or_else(|| self.r128_gain_db.map(|gain| gain + 5.0))
    }

    fn tagged(mut self) -> Self {
        self.source = self.gain().map(|_| Source::Tag);
        self
    }

    /// Keep a plausible tag. Otherwise write the measurement in its place.
    fn complete(&mut self, measured: Option<crate::sonic::Mix>) {
        let Some(mix) = measured else { return };
        let gain = -18.0 - mix.integrated_lufs;
        let peak = 10f64.powf(mix.true_peak_dbtp / 20.0);
        if self
            .gain()
            .is_some_and(|tag| (tag - gain).abs() <= TAG_TOLERANCE_DB)
        {
            self.peak = self.peak.or(Some(peak));
            return;
        }
        *self = Self {
            replay_gain_db: Some(gain.clamp(-96.0, 60.0)),
            r128_gain_db: None,
            peak: Some(peak),
            source: Some(Source::Measured),
        };
    }

    fn track(tags: &[&Value]) -> Self {
        Self {
            replay_gain_db: tag(tags, "replaygain_track_gain", replay_gain),
            r128_gain_db: tag(tags, "r128_track_gain", r128_gain),
            peak: tag(tags, "replaygain_track_peak", peak),
            source: None,
        }
        .tagged()
    }

    fn album(tags: &[&Value]) -> Self {
        Self {
            replay_gain_db: tag(tags, "replaygain_album_gain", replay_gain),
            r128_gain_db: tag(tags, "r128_album_gain", r128_gain),
            peak: tag(tags, "replaygain_album_peak", peak),
            source: None,
        }
        .tagged()
    }
}

/// Source sample counts. Decoders and demuxers may already account for them.
#[derive(Serialize, JsonSchema)]
pub(super) struct Gapless {
    delay_samples: Option<u32>,
    padding_samples: Option<u32>,
}

impl Gapless {
    /// The samples an encoded copy adds before and after the song.
    pub(super) fn exact(delay_samples: u32, padding_samples: u32) -> Self {
        Self {
            delay_samples: Some(delay_samples),
            padding_samples: Some(padding_samples),
        }
    }
}

pub(super) fn describe(probe: &Value, stream: &Value, album_playback: bool) -> (Loudness, Gapless) {
    let tags = [
        &stream["tags"],
        &probe["music"]["tags"],
        &probe["format"]["tags"],
    ];
    // The rich music tags can contain both container and stream metadata.
    let tags = if probe["streams"].as_array().is_some_and(|streams| {
        streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .count()
            > 1
    }) {
        &tags[..1]
    } else {
        &tags[..]
    };
    let gapless = &stream["gapless"];
    let mut loudness = Loudness {
        mode: Mode::Track,
        gain_db: None,
        peak_limited: false,
        gain_source: None,
        track: Level::track(tags),
        album: Level::album(tags),
        measured: None,
        measured_album: None,
        album_playback,
    };
    loudness.choose();
    (
        loudness,
        Gapless {
            delay_samples: samples(&gapless["delay_samples"]),
            padding_samples: samples(&gapless["padding_samples"]),
        },
    )
}

fn samples(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
}

fn tag(tags: &[&Value], key: &str, parse: fn(&str) -> Option<f64>) -> Option<f64> {
    tags.iter().find_map(|tags| {
        tags.as_object()?.iter().find_map(|(name, value)| {
            if !name.eq_ignore_ascii_case(key) {
                return None;
            }
            if let Some(values) = value.as_array() {
                return values.iter().filter_map(Value::as_str).find_map(parse);
            }
            parse(value.as_str()?)
        })
    })
}

fn replay_gain(text: &str) -> Option<f64> {
    let text = text.trim();
    let value = match text.split_at_checked(text.len().saturating_sub(2)) {
        Some((value, unit)) if unit.eq_ignore_ascii_case("db") => value.trim_end(),
        _ => text,
    };
    value.parse().ok().filter(|db| (-96.0..=60.0).contains(db))
}

fn r128_gain(text: &str) -> Option<f64> {
    // RFC 7845 stores a signed Q7.8 value.
    Some(f64::from(text.trim().parse::<i16>().ok()?) / 256.0)
}

fn peak(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|peak| peak.is_finite() && *peak > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn selects_peak_safe_album_and_track_gain() {
        let probe = json!({"music":{"tags":{
            "replaygain_track_gain":["bad", " +4.50 dB "],
            "R128_TRACK_GAIN":["-1536"],
            "replaygain_track_peak":["1.25"],
            "replaygain_album_gain":["+8 DB"],
            "r128_album_gain":["-2048"],
            "replaygain_album_peak":["2.0"]
        }}});
        let (album, _) = describe(&probe, &Value::Null, true);
        assert_eq!(
            to_value(album).unwrap(),
            json!({
                "mode": "album", "gain_db": -20.0 * 2.0_f64.log10(),
                "gain_source": "replay_gain", "peak_limited": true,
                "track": {"replay_gain_db": 4.5, "r128_gain_db": -6.0, "peak": 1.25, "source": "tag"},
                "album": {"replay_gain_db": 8.0, "r128_gain_db": -8.0, "peak": 2.0, "source": "tag"}
            })
        );
        let (track, _) = describe(&probe, &Value::Null, false);
        assert_eq!(track.gain_db, Some(-20.0 * 1.25_f64.log10()));
        assert!(matches!(track.mode, Mode::Track));
    }

    #[test]
    fn adjusts_r128_reference_and_falls_back_to_track() {
        let stream = json!({"tags":{
            "R128_TRACK_GAIN":"+256",
            "R128_ALBUM_GAIN":"-32769",
            "replaygain_track_gain":"61 dB",
            "replaygain_album_gain":"NaN",
            "replaygain_album_peak":"0"
        }});
        let (fallback, _) = describe(&Value::Null, &stream, true);
        assert!(matches!(fallback.mode, Mode::Track));
        assert_eq!(fallback.track.r128_gain_db, Some(1.0));
        assert_eq!(fallback.gain_db, Some(6.0));
        assert!(fallback.album.peak.is_none());

        let probe = json!({"format":{"tags":{"r128_album_gain":"-6656"}}});
        let (album, _) = describe(&probe, &stream, true);
        assert!(matches!(album.mode, Mode::Album));
        assert_eq!(album.album.r128_gain_db, Some(-26.0));
        assert_eq!(album.gain_db, Some(-21.0));
    }

    #[test]
    fn album_gain_uses_track_peak_if_album_peak_is_unknown() {
        let stream = json!({"tags":{
            "R128_ALBUM_GAIN":"-1536", "replaygain_track_peak":"2.0",
            "replaygain_album_peak":"inf"
        }});
        let (album, _) = describe(&Value::Null, &stream, true);
        assert!(matches!(album.mode, Mode::Album));
        assert_eq!(album.gain_db, Some(-20.0 * 2.0_f64.log10()));
    }

    #[test]
    fn measurements_fill_missing_and_implausible_tags() {
        let level = |lufs| crate::sonic::Mix {
            integrated_lufs: lufs,
            true_peak_dbtp: -6.0,
        };
        let stream = json!({"tags":{"replaygain_track_gain":"40 dB"}});
        let (mut loudness, _) = describe(&Value::Null, &stream, true);
        loudness.apply(Some(level(-20.0)), Some(level(-16.0)));
        assert!(matches!(loudness.mode, Mode::Album));
        assert_eq!(loudness.gain_db, Some(-2.0));
        assert_eq!(loudness.track.replay_gain_db, Some(2.0));
        assert_eq!(loudness.gain_source, Some("original_mix"));
    }

    #[test]
    fn keeps_source_sample_counts_and_ignores_other_streams_tags() {
        let probe = json!({
            "music":{"tags":{"replaygain_track_gain":["-9.0 dB"]}},
            "streams":[{"codec_type":"audio"}, {"codec_type":"audio"}]
        });
        let selected = json!({"gapless":{"delay_samples":576, "padding_samples":0}});
        let (loudness, gapless) = describe(&probe, &selected, true);
        assert!(loudness.gain_db.is_none());
        assert_eq!(
            to_value(gapless).unwrap(),
            json!({"delay_samples":576, "padding_samples":0})
        );

        let selected = json!({"gapless":{"delay_samples":-1, "padding_samples":4294967296_u64}});
        let (_, gapless) = describe(&Value::Null, &selected, false);
        assert_eq!(
            to_value(gapless).unwrap(),
            json!({"delay_samples":null, "padding_samples":null})
        );
    }
}
