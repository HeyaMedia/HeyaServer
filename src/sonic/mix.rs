//! Measure the complete source mix. The mono signal used by the embedding
//! model can have a different peak and even cancel out in antiphase.
use super::beats::{Sound, WINDOW};
use crate::library::{probe, volume::MediaInput};
use ebur128::{EbuR128, Mode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, time::timeout};

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug)]
#[schemars(rename = "MixLoudness")]
pub(crate) struct Mix {
    pub integrated_lufs: f64,
    pub true_peak_dbtp: f64,
}

impl Mix {
    pub(crate) fn from_levels(loudness: Option<f32>, peak: Option<f32>) -> Option<Self> {
        Some(Self {
            integrated_lufs: f64::from(loudness.filter(|level| level.is_finite())?),
            true_peak_dbtp: f64::from(peak.filter(|level| level.is_finite())?),
        })
    }
}

/// One decode of the whole song: its level and the 400 ms blocks that the
/// album level is made from.
#[derive(Clone, Debug)]
pub(crate) struct Meter {
    pub mix: Mix,
    /// See [`super::album`].
    pub blocks: Vec<i32>,
    pub edges: super::edges::Edges,
}

/// The true peak of audio in the AU format with 32-bit floats, as it arrives.
/// FFmpeg resamples to 192 kHz in double precision for it, which costs more than
/// the rest of the measurement together.
#[derive(Default)]
struct Peak {
    /// What is not yet a whole header or frame.
    rest: Vec<u8>,
    meter: Option<(EbuR128, usize)>,
    samples: Vec<f32>,
    edges: super::edges::Follower,
    rate: u32,
    /// Only the curve. The true peak costs more than all else.
    light: bool,
    /// The sound of both ends in one channel, only for the light way.
    first: Vec<f32>,
    last: VecDeque<f32>,
    frames: usize,
}

impl Peak {
    fn add(&mut self, bytes: &[u8]) -> Option<()> {
        self.rest.extend_from_slice(bytes);
        if self.meter.is_none() {
            let words = self.rest.as_chunks::<4>().0;
            let &[magic, offset, _, encoding, rate, channels, ..] = words else {
                return Some(());
            };
            let [offset, encoding, rate, channels] =
                [offset, encoding, rate, channels].map(u32::from_be_bytes);
            if &magic != b".snd" || encoding != 6 || !(24..=4096).contains(&offset) {
                return None;
            }
            if self.rest.len() < offset as usize {
                return Some(());
            }
            self.rest.drain(..offset as usize);
            let meter = EbuR128::new(
                channels,
                rate,
                if self.light {
                    Mode::M
                } else {
                    Mode::TRUE_PEAK | Mode::M
                },
            )
            .ok()?;
            self.rate = rate;
            self.meter = Some((meter, channels as usize));
        }
        let (meter, channels) = self.meter.as_mut()?;
        let whole = self.rest.len() / (4 * *channels) * (4 * *channels);
        self.samples.clear();
        self.samples.extend(
            self.rest[..whole]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&bytes| f32::from_be_bytes(bytes)),
        );
        self.rest.drain(..whole);
        if self.light {
            let most = (WINDOW * self.rate) as usize;
            for frame in self.samples.chunks_exact(*channels) {
                let mono = frame.iter().sum::<f32>() / *channels as f32;
                if self.first.len() < most {
                    self.first.push(mono);
                }
                if self.last.len() == most {
                    self.last.pop_front();
                }
                self.last.push_back(mono);
            }
            self.frames += whole / (4 * *channels);
        }
        // The meter knows only the latest sound, so it stops at each tenth of a
        // second for the curve.
        let mut rest = &self.samples[..];
        while !rest.is_empty() {
            let frames = self.edges.left(self.rate).min(rest.len() / *channels);
            let (now, later) = rest.split_at(frames * *channels);
            meter.add_frames_f32(now).ok()?;
            self.edges.add(now, *channels, self.rate, meter);
            rest = later;
        }
        Some(())
    }

    /// In dBTP. Digital silence has none.
    fn level(&self) -> Option<f64> {
        let (meter, channels) = self.meter.as_ref()?;
        let mut highest = 0.0_f64;
        for channel in 0..*channels as u32 {
            highest = highest.max(meter.true_peak(channel).ok()?);
        }
        Some(20.0 * highest.log10()).filter(|level| level.is_finite())
    }
}

/// Read all of the sound that a program writes.
fn peak(mut sound: impl std::io::Read, light: bool) -> Option<Peak> {
    let mut peak = Peak {
        light,
        ..Peak::default()
    };
    // About a second of music.
    let mut bytes = vec![0; 256 << 10];
    loop {
        match sound.read(&mut bytes) {
            Ok(0) => return Some(peak),
            Ok(n) => peak.add(&bytes[..n])?,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// The momentary loudness every 100 ms, which is each gating block of EBU R128.
fn momentary(printed: &[u8]) -> Vec<f64> {
    String::from_utf8_lossy(printed)
        .lines()
        .filter_map(|line| line.strip_prefix("lavfi.r128.M=")?.trim().parse().ok())
        .collect()
}

fn read(peak: &Peak, log: &[u8]) -> Option<Meter> {
    let blocks = super::album::histogram(&momentary(log));
    Some(Meter {
        mix: Mix {
            integrated_lufs: super::album::integrated([blocks.as_slice()])?,
            true_peak_dbtp: peak.level()?,
        },
        blocks,
        edges: peak.edges.edges(peak.rate),
    })
}

fn complete(log: &[u8], duration: f64) -> bool {
    let text = String::from_utf8_lossy(log);
    if !text.contains("progress=end") {
        return false;
    }
    let microseconds = text.lines().rev().find_map(|line| {
        line.strip_prefix("out_time_us=")?
            .trim()
            .parse::<u64>()
            .ok()
    });
    microseconds.is_some_and(|us| super::enough(us as f64 / 1_000_000.0, duration))
}

/// Only publish a complete measurement from a successful decoder. A missing
/// filter or a damaged file must not discard a usable model inference.
///
/// `print` also writes the first seconds as 16 kHz mono PCM from the same
/// decode, for the fingerprint or the analysis.
pub(super) async fn measure(
    input: &MediaInput,
    recovered_duration: Option<f64>,
    duration_ms: Option<i64>,
    print: Option<(&Path, u32)>,
) -> Option<Meter> {
    let mut meter = crate::background::tool("ffmpeg");
    if recovered_duration.is_some() {
        // A damaged file. Its loudness is that of the part that decodes, the
        // whole of it even for works longer than the ten-minute sample.
        meter.args([
            "-max_error_rate",
            super::DAMAGED,
            "-progress",
            "pipe:2",
            "-stats_period",
            "3600",
        ]);
    } else {
        meter.arg("-xerror");
    }
    meter
        .args([
            "-nostdin",
            "-nostats",
            "-v",
            "error",
            "-y",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-threads",
            "2",
            "-i",
        ])
        .arg(input)
        .args([
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-af",
            "ebur128=metadata=1:peak=none:framelog=verbose,\
             ametadata=mode=print:key=lavfi.r128.M:file=pipe\\\\:2",
            "-c:a",
            "pcm_f32be",
            "-f",
            "au",
            "pipe:1",
        ]);
    if let Some((path, seconds)) = print {
        let seconds = seconds.to_string();
        meter
            .args([
                "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", &seconds, "-f", "s16le",
            ])
            .arg(path);
    }
    let _turn = crate::background::turn(Duration::from_secs(90)).await;
    let mut child = meter
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    #[cfg(unix)]
    let stdout = std::fs::File::from(stdout.into_owned_fd().ok()?);
    #[cfg(windows)]
    let stdout = std::fs::File::from(stdout.into_owned_handle().ok()?);
    // Ten lines a second: 32 MiB holds more than ten hours.
    let mut stderr = child.stderr.take()?.take(32 << 20);
    // Long works get longer than the ninety seconds of a song.
    let seconds = (duration_ms.unwrap_or_default().max(0) as u64 / 20_000).clamp(90, 600);
    timeout(Duration::from_secs(seconds), async {
        let mut log = Vec::new();
        // All of the decoded song, so not on the threads that answer requests.
        // It ends with the program, also when nobody waits for it any more.
        let sound = crate::background::compute(move || peak(stdout, false));
        let (peak, err) = tokio::join!(sound, stderr.read_to_end(&mut log));
        let peak = peak.ok()??;
        err.ok()?;
        if stderr.limit() == 0 || !child.wait().await.ok()?.success() {
            return None;
        }
        if recovered_duration.is_some_and(|seconds| !complete(&log, seconds)) {
            return None;
        }
        read(&peak, &log)
    })
    .await
    .ok()
    .flatten()
}

/// A part of a song: its curve, and the sound of its first and its last part.
pub(crate) struct Part {
    pub edges: super::edges::Edges,
    pub first: Sound,
    pub last: Sound,
}

/// How a part of a song begins and ends, by its curve alone. `from` is a whole
/// tenth of a second, `most` the seconds to read.
pub(super) async fn follow(input: &MediaInput, from_ms: i32, most: Option<u32>) -> Option<Part> {
    let mut ffmpeg = crate::background::tool("ffmpeg");
    // Old files have a name tag behind the music that reads as a broken packet.
    ffmpeg.args(["-max_error_rate", super::DAMAGED, "-nostdin", "-v", "error"]);
    ffmpeg.args(["-protocol_whitelist", input.protocols()]);
    ffmpeg.args(["-format_whitelist", probe::FORMATS, "-threads", "1"]);
    if from_ms > 0 {
        ffmpeg.args(["-ss", &format!("{:.1}", f64::from(from_ms) / 1000.0)]);
    }
    if let Some(most) = most {
        ffmpeg.args(["-t", &most.to_string()]);
    }
    ffmpeg.arg("-i").arg(input);
    ffmpeg.args(["-map", "0:a:0", "-map_metadata", "-1", "-c:a", "pcm_f32be"]);
    ffmpeg.args(["-f", "au", "pipe:1"]);
    let _turn = crate::background::turn(Duration::from_secs(90)).await;
    let mut child = ffmpeg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    #[cfg(unix)]
    let stdout = std::fs::File::from(stdout.into_owned_fd().ok()?);
    #[cfg(windows)]
    let stdout = std::fs::File::from(stdout.into_owned_handle().ok()?);
    timeout(Duration::from_secs(600), async {
        let sound = crate::background::compute(move || peak(stdout, true));
        let peak = sound.await.ok()??;
        child.wait().await.ok()?.success().then_some(())?;
        peak.meter.as_ref()?;
        let rate = peak.rate;
        let ms = |frames: usize| f64::from(from_ms) + frames as f64 * 1000.0 / f64::from(rate);
        Some(Part {
            edges: peak.edges.edges(rate),
            last: Sound {
                from_ms: ms(peak.frames - peak.last.len()),
                mono: peak.last.into(),
                rate,
            },
            first: Sound {
                from_ms: ms(0),
                mono: peak.first,
                rate,
            },
        })
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_needs_enough_of_the_mix() {
        let report = b"out_time_us=600000000\nprogress=end\n";
        assert!(complete(report, 600.02));
        assert!(complete(report, 640.0));
        assert!(!complete(b"out_time_us=20000000\nprogress=end\n", 640.0));
        assert!(!complete(b"out_time_us=1000000\nprogress=continue\n", 1.0));
    }
    #[test]
    fn read_the_blocks_and_the_true_peak() {
        // A tone at a quarter of the rate, sampled 3 dB beside its peaks.
        let mut sound = b".snd".to_vec();
        for word in [28_u32, u32::MAX, 6, 48_000, 2, 0] {
            sound.extend(word.to_be_bytes());
        }
        for i in 0..48_000 {
            let left = if i % 4 < 2 { 0.5_f32 } else { -0.5 };
            sound.extend(left.to_be_bytes());
            sound.extend((left / 2.0).to_be_bytes());
        }
        let log = b"frame:0 pts:0\nlavfi.r128.M=-23.000\nframe:1\nlavfi.r128.M=-23.000\n";
        // Pipes cut the header and the samples anywhere.
        for size in [7, 4096, sound.len()] {
            let mut peak = Peak::default();
            for bytes in sound.chunks(size) {
                peak.add(bytes).unwrap();
            }
            let meter = read(&peak, log).unwrap();
            assert!((meter.mix.integrated_lufs + 23.0).abs() < 0.06);
            assert!((meter.mix.true_peak_dbtp + 3.01).abs() < 0.2, "{meter:?}");
            assert!(read(&peak, b"lavfi.r128.M=-120.7\n").is_none());
        }
        assert!(Peak::default().add(&[0; 24]).is_none());
        assert!(read(&Peak::default(), log).is_none());
    }
}
