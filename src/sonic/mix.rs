//! Measure the complete source mix. The mono signal used by the embedding
//! model can have a different peak and even cancel out in antiphase.
use crate::library::{probe, volume::MediaInput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{process::Stdio, time::Duration};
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

    pub fn gain_db(self) -> f64 {
        // Match the native -18 LUFS reference. Avoid positive true peaks.
        (-18.0 - self.integrated_lufs)
            .min(-self.true_peak_dbtp)
            .clamp(-96.0, 60.0)
    }
}

fn summary(log: &[u8]) -> Option<Mix> {
    let log = String::from_utf8_lossy(log);
    let (_, summary) = log.rsplit_once("[Parsed_loudnorm_")?;
    let (_, summary) = summary.split_once(']')?;
    let value = serde_json::Deserializer::from_str(summary.trim_start())
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    let input = |key: &str| {
        value[key]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    };
    let integrated_lufs = input("input_i")?;
    let true_peak_dbtp = input("input_tp")?;
    Some(Mix {
        integrated_lufs,
        true_peak_dbtp,
    })
}

fn complete(log: &[u8], duration: f64) -> bool {
    let text = String::from_utf8_lossy(log);
    if !text.trim_end().ends_with("progress=end") {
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
pub(super) async fn measure(input: &MediaInput, recovered_duration: Option<f64>) -> Option<Mix> {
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
    let mut child = meter
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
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
            "loudnorm=I=-18:TP=-1:print_format=json",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stderr = child.stderr.take()?.take(1 << 20);
    timeout(Duration::from_secs(90), async {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).await.ok()?;
        if stderr.limit() == 0 || !child.wait().await.ok()?.success() {
            return None;
        }
        if recovered_duration.is_some_and(|seconds| !complete(&bytes, seconds)) {
            return None;
        }
        summary(&bytes)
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
    fn use_only_input_levels_from_the_meter() {
        let raw = br#"[Parsed_loudnorm_0 @ 0x100]
            {"input_i":"-23.38","input_tp":"-1.11","output_i":"-18.0"}
            finished"#;
        assert_eq!(summary(raw).unwrap().gain_db(), 1.11);
        assert!(summary(br#"{"input_i":"-10","input_tp":"-5"}"#).is_none());
        assert!(
            summary(br#"[Parsed_loudnorm_0 @ 0] {"input_i":"-inf","input_tp":"-inf"}"#).is_none()
        );
    }
}
