//! CLAP2 reads 32 kHz float PCM as patches of a log-mel spectrogram. The
//! layout follows open_clip's audio front end.
use super::{File, MediaInput, inference, probe};
use anyhow::{Context, Result, ensure};
use rustfft::{FftPlanner, num_complex::Complex32};
use std::{f32::consts::TAU, path::PathBuf};

pub(super) const WIDTH: usize = 512;
const RATE: usize = 32_000;
const CLIP: usize = RATE * 10;
const FRAME: usize = 1024;
const HOP: usize = 320;
const BANDS: usize = 128;
/// A patch is 16 bands by 16 frames.
const SIDE: usize = 16;
const FRAMES: usize = CLIP / HOP + 1;
/// The last patch in time is filled up with the quietest value of the window.
const TIMES: usize = FRAMES.div_ceil(SIDE);
pub(super) const PATCHES: usize = BANDS / SIDE * TIMES;
pub(super) const PATCH: usize = SIDE * SIDE;

pub(super) fn normalize(mut vector: Vec<f32>) -> Result<Vec<f32>> {
    let norm = vector
        .iter()
        .map(|&x| f64::from(x).powi(2))
        .sum::<f64>()
        .sqrt();
    ensure!(
        vector.len() == WIDTH && norm.is_finite() && norm > 1e-8,
        "invalid CLAP embedding"
    );
    for value in &mut vector {
        *value *= norm.recip() as f32;
    }
    Ok(vector)
}

fn starts(samples: usize) -> Vec<usize> {
    let last = samples.saturating_sub(CLIP);
    let mut positions = [0.2, 0.5, 0.8]
        .map(|fraction| {
            let center = (samples as f64 * fraction).round() as usize;
            center.saturating_sub(CLIP / 2).min(last)
        })
        .to_vec();
    positions.dedup();
    positions
}

// Seek to a whole second before the window, then trim after resampling. This
// keeps the resampler phase and bounds both memory and work on long tracks.
async fn window(input: &MediaInput, start: usize, expected: usize) -> Result<Vec<u8>> {
    let seek = (start / RATE).saturating_sub(1);
    let offset = start - seek * RATE;
    let mut ffmpeg = crate::background::tool("ffmpeg");
    ffmpeg.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        input.protocols(),
        "-format_whitelist",
        probe::FORMATS,
        "-threads",
        "2",
        "-max_error_rate",
        super::DAMAGED,
    ]);
    if seek > 0 {
        ffmpeg.arg("-ss").arg(seek.to_string());
    }
    ffmpeg
        .arg("-i")
        .arg(input)
        .args(["-map", "0:a:0", "-vn", "-af"])
        .arg(format!(
            "aresample=32000,atrim=start_sample={offset}:end_sample={}",
            offset + CLIP
        ))
        .args(["-ac", "1", "-f", "f32le", "pipe:1"]);
    let bytes = probe::output(ffmpeg, (CLIP * 4) as u64).await;
    input.whole()?;
    let bytes = bytes?.context("CLAP audio decode failed")?;
    ensure!(
        !bytes.is_empty()
            && bytes.len() % 4 == 0
            // A damaged place shortens a window, which is then repeated.
            && bytes.len() / 4 >= expected / 2
            && bytes.len() / 4 <= expected + RATE / 10,
        "incomplete CLAP audio window"
    );
    Ok(bytes)
}

/// Triangles on the HTK mel scale, not scaled by their width.
fn filters() -> Vec<Vec<(usize, f32)>> {
    let mel = |hz: f32| 2595. * (1. + hz / 700.).log10();
    let (low, high) = (mel(50.), mel(16_000.));
    let edges: Vec<_> = (0..BANDS + 2)
        .map(|i| {
            let m = low + (high - low) * i as f32 / (BANDS + 1) as f32;
            700. * (10_f32.powf(m / 2595.) - 1.)
        })
        .collect();
    edges
        .windows(3)
        .map(|v| {
            (0..=FRAME / 2)
                .filter_map(|k| {
                    let f = (k * RATE) as f32 / FRAME as f32;
                    let response = ((f - v[0]) / (v[1] - v[0])).min((v[2] - f) / (v[2] - v[1]));
                    (response > 0.).then_some((k, response))
                })
                .collect()
        })
        .collect()
}

/// One row of `BANDS` decibel values for each frame.
fn mel(bytes: &[u8]) -> Vec<f32> {
    // A short song is repeated up to the length of the window.
    let samples = bytes.as_chunks::<4>().0;
    let pcm: Vec<_> = samples
        .iter()
        .cycle()
        .take(CLIP)
        .map(|&bytes| f32::from_le_bytes(bytes))
        .collect();
    let fft = FftPlanner::new().plan_fft_forward(FRAME);
    let hann: Vec<_> = (0..FRAME)
        .map(|i| 0.5 - 0.5 * (TAU * i as f32 / FRAME as f32).cos())
        .collect();
    let bank = filters();
    let mut frame = [Complex32::default(); FRAME];
    let mut features = Vec::with_capacity(FRAMES * BANDS);
    for center in (0..=CLIP).step_by(HOP) {
        for (i, bin) in frame.iter_mut().enumerate() {
            // Reflect both edges without repeating the edge sample.
            let index = (center + i).abs_diff(FRAME / 2);
            let index = index.min(2 * (CLIP - 1) - index);
            *bin = Complex32::new(pcm[index] * hann[i], 0.);
        }
        fft.process(&mut frame);
        for band in &bank {
            let power = band
                .iter()
                .map(|&(i, w)| frame[i].norm_sqr() * w)
                .sum::<f32>();
            features.push(10. * power.max(1e-10).log10());
        }
    }
    features
}

/// The patches of a window: all times of the lowest 16 bands, then of the next.
/// Within a patch a band holds its 16 frames.
fn patches(features: &[f32]) -> Vec<f32> {
    let floor = features.iter().copied().fold(f32::INFINITY, f32::min);
    let mut patches = Vec::with_capacity(PATCHES * PATCH);
    for band in (0..BANDS).step_by(SIDE) {
        for start in (0..TIMES).map(|time| time * SIDE) {
            for bin in band..band + SIDE {
                for time in start..start + SIDE {
                    let value = features.get(time * BANDS + bin);
                    patches.push(value.copied().unwrap_or(floor));
                }
            }
        }
    }
    patches
}

pub(super) async fn audio(
    file: &File,
    input: &MediaInput,
    analyzed_ms: u64,
    dir: PathBuf,
) -> Result<Vec<f32>> {
    // Discogs stops decoding after ten minutes. Position CLAP windows across
    // the whole recording even when only a prefix has Discogs measurements.
    let duration = if analyzed_ms >= 600_000 || analyzed_ms == 0 {
        probe::read(file).await?["format"]["duration"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .context("unknown CLAP duration")?
    } else {
        analyzed_ms as f64 / 1000.
    };
    ensure!(
        duration.is_finite() && duration > 0.,
        "invalid CLAP duration"
    );
    let samples = (duration * RATE as f64).round() as usize;
    let mut clips = Vec::new();
    let mut failed = None;
    for start in starts(samples) {
        match window(input, start, samples.min(CLIP)).await {
            Ok(clip) => clips.push(clip),
            Err(err) => {
                input.whole()?;
                super::damaged("a part is left out of the description");
                failed = Some(err);
            }
        }
    }
    if let Some(err) = failed
        && clips.is_empty()
    {
        return Err(err);
    }
    crate::background::compute(move || {
        let windows: Vec<_> = clips.iter().map(|clip| patches(&mel(clip))).collect();
        inference::audio(&dir, &windows)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_and_clipping() {
        assert_eq!(starts(100 * RATE), [15 * RATE, 45 * RATE, 75 * RATE]);
        assert_eq!(starts(12 * RATE), [0, RATE, 2 * RATE]);
        assert_eq!(starts(8 * RATE), [0]);
    }

    #[test]
    fn normalized_vectors_are_finite_and_nonempty() {
        assert!(normalize(vec![0.; WIDTH]).is_err());
        assert!(normalize(vec![f32::NAN; WIDTH]).is_err());
        assert!(normalize(vec![1.; WIDTH - 1]).is_err());
        let v = normalize(vec![3.; WIDTH]).unwrap();
        assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.).abs() < 1e-5);
    }

    #[test]
    fn short_audio_repeats_and_patches_are_laid_out() {
        let tone: Vec<_> = (0..3 * RATE)
            .flat_map(|i| (TAU * 440. * i as f32 / RATE as f32).sin().to_le_bytes())
            .collect();
        let features = mel(&tone);
        assert_eq!(features.len(), FRAMES * BANDS);
        // Three seconds are 300 frames. Compare frames away from the edges.
        assert_eq!(
            &features[2 * BANDS..3 * BANDS],
            &features[302 * BANDS..303 * BANDS]
        );
        let numbered: Vec<_> = (0..FRAMES * BANDS).map(|i| i as f32).collect();
        let found = patches(&numbered);
        assert_eq!((PATCHES, found.len()), (504, 504 * 256));
        // Patch 1 starts at frame 16, its second band row at bin 1.
        assert_eq!(found[PATCH], (16 * BANDS) as f32);
        assert_eq!(found[PATCH + SIDE], (16 * BANDS + 1) as f32);
        // Patch 63 starts at bin 16.
        assert_eq!(found[TIMES * PATCH], 16.);
        // The last patch has 9 frames of the window and 7 filled ones.
        assert_eq!(found[(TIMES - 1) * PATCH + 8], (1000 * BANDS) as f32);
        assert_eq!(found[(TIMES - 1) * PATCH + 9], 0.);
    }
}
