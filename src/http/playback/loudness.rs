use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, JsonSchema)]
pub(super) struct Loudness {
    mode: Mode,
    gain_db: Option<f64>,
    /// Whether a known peak constrained the requested normalization gain.
    peak_limited: bool,
    gain_source: Option<&'static str>,
    track: Level,
    album: Level,
    #[serde(skip_serializing_if = "Option::is_none")]
    measured: Option<crate::sonic::Mix>,
}

impl Loudness {
    pub(super) fn unity(&mut self) {
        self.gain_db = None;
        self.peak_limited = false;
        self.gain_source = None;
    }

    pub(super) async fn fallback(
        &mut self,
        pool: &sqlx::PgPool,
        file_id: uuid::Uuid,
        stamp: &str,
        probe: &Value,
    ) -> sqlx::Result<()> {
        // The meter measures the first audio stream. Never transfer its
        // gain to another mix or replace an explicit tag.
        if self.gain_db.is_some()
            || !probe["streams"].as_array().is_some_and(|s| {
                s.iter()
                    .filter(|stream| stream["codec_type"] == "audio")
                    .count()
                    == 1
            })
        {
            return Ok(());
        }
        let mut measured = crate::sonic::mix_for_file(pool, file_id, stamp).await?;
        if measured.is_none() {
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
                if let Ok(Ok(Ok(level))) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), task).await
                {
                    measured = level;
                }
            }
        }
        if let Some(mix) = measured {
            self.gain_db = Some(mix.gain_db());
            self.peak_limited = -18.0 - mix.integrated_lufs > -mix.true_peak_dbtp;
            self.gain_source = Some("original_mix");
            self.measured = Some(mix);
        }
        Ok(())
    }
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
}

impl Level {
    fn gain(&self) -> Option<f64> {
        // Match native playback's ReplayGain reference of -18 LUFS.
        self.replay_gain_db
            .or_else(|| self.r128_gain_db.map(|gain| gain + 5.0))
    }

    fn track(tags: &[&Value]) -> Self {
        Self {
            replay_gain_db: tag(tags, "replaygain_track_gain", replay_gain),
            r128_gain_db: tag(tags, "r128_track_gain", r128_gain),
            peak: tag(tags, "replaygain_track_peak", peak),
        }
    }

    fn album(tags: &[&Value]) -> Self {
        Self {
            replay_gain_db: tag(tags, "replaygain_album_gain", replay_gain),
            r128_gain_db: tag(tags, "r128_album_gain", r128_gain),
            peak: tag(tags, "replaygain_album_peak", peak),
        }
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
    let track = Level::track(tags);
    let album = Level::album(tags);
    let (mode, gain, peak) = match album.gain().filter(|_| album_playback) {
        Some(gain) => (Mode::Album, Some(gain), album.peak.or(track.peak)),
        None => (Mode::Track, track.gain(), track.peak),
    };
    let gain_db = gain.map(|db| peak.map_or(db, |p| db.min(-20.0 * p.log10())));
    let level = match mode {
        Mode::Album => &album,
        Mode::Track => &track,
    };
    let gain_source = gain.map(|_| {
        if level.replay_gain_db.is_some() {
            "replay_gain"
        } else {
            "r128"
        }
    });
    let gapless = &stream["gapless"];
    (
        Loudness {
            mode,
            gain_db,
            peak_limited: gain_db < gain,
            gain_source,
            track,
            album,
            measured: None,
        },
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
                "track": {"replay_gain_db": 4.5, "r128_gain_db": -6.0, "peak": 1.25},
                "album": {"replay_gain_db": 8.0, "r128_gain_db": -8.0, "peak": 2.0}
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
