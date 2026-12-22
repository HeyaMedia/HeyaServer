//! Measure the complete source mix. The mono signal used by the embedding
//! model can have a different peak and even cancel out in antiphase.
use crate::library::{probe, volume::MediaInput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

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
}

fn peak(log: &[u8]) -> Option<f64> {
    let log = String::from_utf8_lossy(log);
    let (_, summary) = log.rsplit_once("True peak:")?;
    summary
        .lines()
        .find_map(|line| line.trim().strip_prefix("Peak:"))?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|peak| peak.is_finite())
}

/// The momentary loudness every 100 ms, which is each gating block of EBU R128.
fn momentary(printed: &[u8]) -> Vec<f64> {
    String::from_utf8_lossy(printed)
        .lines()
        .filter_map(|line| line.strip_prefix("lavfi.r128.M=")?.trim().parse().ok())
        .collect()
}

fn read(log: &[u8], printed: &[u8]) -> Option<Meter> {
    let blocks = super::album::histogram(&momentary(printed));
    Some(Meter {
        mix: Mix {
            integrated_lufs: super::album::integrated([blocks.as_slice()])?,
            true_peak_dbtp: peak(log)?,
        },
        blocks,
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
    duration.is_finite()
        && duration > 0.0
        && microseconds.is_some_and(|us| (duration - us as f64 / 1_000_000.0).abs() <= 0.1)
}

/// Only publish a complete measurement from a successful decoder. A missing
/// filter or a damaged file must not discard a usable model inference.
///
/// `print` also writes the first two minutes as 16 kHz mono PCM from the same
/// decode, for the fingerprint.
pub(super) async fn measure(
    input: &MediaInput,
    recovered_duration: Option<f64>,
    duration_ms: Option<i64>,
    print: Option<&Path>,
) -> Option<Meter> {
    let mut meter = Command::new("ffmpeg");
    if recovered_duration.is_some() {
        // The analysis decoder already recovered this file. Require the
        // full duration here, even for works longer than its ten-minute sample.
        meter.args([
            "-max_error_rate",
            "0.001",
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
            "-hide_banner",
            "-nostdin",
            "-nostats",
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
            "ebur128=metadata=1:peak=true:framelog=verbose,\
             ametadata=mode=print:key=lavfi.r128.M:file=-",
            "-f",
            "null",
            "-",
        ]);
    if let Some(path) = print {
        meter
            .args([
                "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", "120", "-f", "s16le",
            ])
            .arg(path);
    }
    let mut child = meter
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    // Ten lines a second: 32 MiB holds more than ten hours.
    let mut stdout = child.stdout.take()?.take(32 << 20);
    let mut stderr = child.stderr.take()?.take(1 << 20);
    // Long works get longer than the ninety seconds of a song.
    let seconds = (duration_ms.unwrap_or_default().max(0) as u64 / 20_000).clamp(90, 600);
    timeout(Duration::from_secs(seconds), async {
        let (mut printed, mut log) = (Vec::new(), Vec::new());
        let (out, err) = tokio::join!(
            stdout.read_to_end(&mut printed),
            stderr.read_to_end(&mut log)
        );
        out.ok()?;
        err.ok()?;
        if stdout.limit() == 0 || stderr.limit() == 0 || !child.wait().await.ok()?.success() {
            return None;
        }
        if recovered_duration.is_some_and(|seconds| !complete(&log, seconds)) {
            return None;
        }
        read(&log, &printed)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_needs_the_entire_mix() {
        let report = b"out_time_us=600000000\nprogress=end\n";
        assert!(complete(report, 600.02));
        assert!(!complete(report, 640.0));
        assert!(!complete(b"out_time_us=1000000\nprogress=continue\n", 1.0));
    }
    #[test]
    fn read_the_blocks_and_the_true_peak() {
        let log = b"Summary:\n  True peak:\n    Peak:       -1.1 dBFS\n";
        let printed = b"frame:0 pts:0\nlavfi.r128.M=-23.000\nframe:1\nlavfi.r128.M=-23.000\n";
        let meter = read(log, printed).unwrap();
        assert!((meter.mix.integrated_lufs + 23.0).abs() < 0.06);
        assert_eq!(meter.mix.true_peak_dbtp, -1.1);
        assert!(read(log, b"lavfi.r128.M=-120.7\n").is_none());
    }
}
