//! Analysis of bounded, 16 kHz mono samples. Model inputs follow the original
//! Heya Discogs pipeline (Slaney scale and area, symmetric Hann, log power).
use super::inference::BATCH;
use anyhow::{Result, ensure};
use ebur128::{EbuR128, Mode};
use rustfft::{FftPlanner, num_complex::Complex32};
use rusty_chromaprint::{Configuration, Fingerprinter};
use serde_json::{Value, json};
use std::f32::consts::TAU;

const RATE: usize = 16000;
const FRAME: usize = 512;
const BANDS: usize = 96;
const HOP: usize = 256;
const FRAMES: usize = 128;

fn window(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| (0.5 - 0.5 * (TAU * i as f32 / (n - 1) as f32).cos()) / 32768.)
        .collect()
}
pub(super) fn mel_bank(
    bands: usize,
    frame: usize,
    rate: usize,
    low: f32,
    high: f32,
) -> Vec<Vec<(usize, f32)>> {
    let step = 6.4_f32.ln() / 27.;
    let mel = |hz: f32| {
        if hz < 1000. {
            hz * 3. / 200.
        } else {
            15. + (hz / 1000.).ln() / step
        }
    };
    let (low, high) = (mel(low), mel(high));
    let edges: Vec<_> = (0..bands + 2)
        .map(|i| {
            let m = low + (high - low) * i as f32 / (bands + 1) as f32;
            if m < 15. {
                m * 200. / 3.
            } else {
                1000. * ((m - 15.) * step).exp()
            }
        })
        .collect();
    edges
        .windows(3)
        .map(|v| {
            (0..=frame / 2)
                .filter_map(|k| {
                    let f = (k * rate) as f32 / frame as f32;
                    let response = ((f - v[0]) / (v[1] - v[0])).min((v[2] - f) / (v[2] - v[1]));
                    (response > 0.).then_some((k, response * 2. / (v[2] - v[0])))
                })
                .collect()
        })
        .collect()
}

pub fn patches(pcm: &[i16]) -> Vec<f32> {
    let fft = FftPlanner::new().plan_fft_forward(FRAME);
    let hann = window(FRAME);
    let bank = mel_bank(BANDS, FRAME, RATE, 0., 8000.);
    let mut buffer = [Complex32::default(); FRAME];
    let mut out = Vec::with_capacity(BATCH * FRAMES * BANDS);
    let last = pcm.len().saturating_sub(FRAMES * HOP);
    for p in 0..BATCH {
        for f in 0..FRAMES {
            let center = p * last / (BATCH - 1) + f * HOP;
            for (i, s) in buffer.iter_mut().enumerate() {
                let idx = (center + i).wrapping_sub(FRAME / 2);
                *s = Complex32::new(
                    pcm.get(idx).copied().unwrap_or_default() as f32 * hann[i],
                    0.,
                );
            }
            fft.process(&mut buffer);
            for band in &bank {
                let power = band
                    .iter()
                    .map(|&(i, w)| buffer[i].norm_sqr() * w)
                    .sum::<f32>();
                out.push((1. + 10000. * power).log10());
            }
        }
    }
    out
}

// Compare the positive changes in short-time RMS at offsets of 300 to
// 1000 ms. Prefer the shortest strong period over its multiples.
fn tempo(energy: &[f32]) -> Option<f32> {
    if energy.len() < 400 {
        return None;
    }
    let onsets: Vec<_> = energy.windows(2).map(|e| (e[1] - e[0]).max(0.)).collect();
    let power = onsets.iter().map(|n| n * n).sum::<f32>();
    if power < 0.005 {
        return None;
    }
    let mut best = 0.25;
    let mut bpm = None;
    for lag in 30..=100 {
        let corr = onsets
            .iter()
            .zip(&onsets[lag..])
            .map(|(x, y)| x * y)
            .sum::<f32>()
            / power;
        if corr > best {
            best = corr;
            bpm = Some(6000. / lag as f32);
        }
    }
    bpm
}

fn key(pcm: &[i16]) -> Option<String> {
    const N: usize = 8192;
    if pcm.len() < N {
        return None;
    }
    let fft = FftPlanner::new().plan_fft_forward(N);
    let mut buffer = vec![Complex32::default(); N];
    let hann = window(N);
    let mut chroma = [0_f32; 12];
    for start in (0..=pcm.len() - N).step_by((pcm.len() / 60).max(N)) {
        for (i, z) in buffer.iter_mut().enumerate() {
            *z = Complex32::new(pcm[start + i] as f32 * hann[i], 0.);
        }
        fft.process(&mut buffer);
        for k in 28..1024 {
            let peak = buffer[k].norm_sqr();
            if peak < 0.001 || peak < buffer[k - 1].norm_sqr() || peak < buffer[k + 1].norm_sqr() {
                continue;
            }
            let hz = (k * RATE) as f32 / N as f32;
            let midi = (69. + 12. * (hz / 440.).log2()).round() as usize;
            chroma[midi % 12] += peak.sqrt();
        }
    }
    let mass = chroma.iter().sum::<f32>();
    if chroma.iter().filter(|v| **v > mass * 0.055).count() < 3 {
        return None;
    }
    let mut best = 0.5;
    let mut prediction = None;
    for (mode, weights) in [
        (
            "major",
            [
                6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
            ],
        ),
        (
            "minor",
            [
                6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
            ],
        ),
    ] {
        let mean = weights.iter().sum::<f32>() / 12.;
        for (root, pitch) in [
            "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
        ]
        .iter()
        .enumerate()
        {
            let (mut xy, mut xx, mut yy) = (0., 0., 0.);
            for (i, w) in weights.iter().enumerate() {
                let x = chroma[(root + i) % 12] - mass / 12.;
                let y = w - mean;
                xy += x * y;
                xx += x * x;
                yy += y * y;
            }
            let score = xy / (xx * yy).sqrt();
            if score > best {
                best = score;
                prediction = Some(format!("{pitch} {mode}"));
            }
        }
    }
    prediction
}

pub(super) fn fingerprint(pcm: &[i16]) -> Result<Vec<u8>> {
    let config = Configuration::preset_test2();
    let mut printer = Fingerprinter::new(&config);
    printer.start(RATE as u32, 1)?;
    printer.consume(&pcm[..pcm.len().min(120 * RATE)]);
    printer.finish();
    Ok(printer
        .fingerprint()
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect())
}

pub fn features(pcm: &[i16]) -> Result<(Value, Vec<u8>)> {
    let energy: Vec<_> = pcm
        .chunks(RATE / 100)
        .map(|frame| {
            (frame
                .iter()
                .map(|&s| (s as f32 / 32768.).powi(2))
                .sum::<f32>()
                / frame.len() as f32)
                .sqrt()
        })
        .collect();
    let duration_ms = pcm.len() / 16;
    let active = |e: &f32| *e >= 0.001;
    let start = energy.iter().position(active);
    ensure!(start.is_some(), "no audible signal");
    let end = energy
        .iter()
        .rposition(active)
        .map(|i| ((i + 1) * 10).min(duration_ms));
    let waveform: Vec<_> = energy
        .chunks(energy.len().div_ceil(256))
        .map(|w| w.iter().copied().fold(0., f32::max))
        .collect();
    let mut meter = EbuR128::new(1, RATE as u32, Mode::I | Mode::TRUE_PEAK)?;
    meter.add_frames_i16(pcm)?;
    let bytes = fingerprint(pcm)?;
    Ok((
        json!({"analyzed_ms":duration_ms,"active_start_ms":start.map(|i|i*10),
        "active_end_ms":end,"waveform":waveform,"mono_lufs":meter.loudness_global()?,
        "mono_true_peak":meter.true_peak(0)?,"bpm":tempo(&energy),"key":key(pcm)}),
        bytes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn click_chord_and_silence() {
        let mut clicks = vec![0.; 800];
        for i in (10..800).step_by(50) {
            clicks[i] = 1.;
        }
        assert_eq!(tempo(&clicks), Some(120.));
        assert_eq!(tempo(&[0.; 800]), None);
        assert!(features(&[0; RATE]).is_err());
        let chord: Vec<_> = (0..RATE * 2)
            .map(|i| {
                [261.63, 329.63, 392.]
                    .iter()
                    .map(|f| 6000. * (TAU * i as f32 * f / RATE as f32).sin())
                    .sum::<f32>() as i16
            })
            .collect();
        assert_eq!(key(&chord).as_deref(), Some("C major"));
        let patches = patches(&chord);
        assert_eq!(patches.len(), BATCH * 128 * 96);
        assert!(patches.iter().all(|v| v.is_finite()));
    }
}
