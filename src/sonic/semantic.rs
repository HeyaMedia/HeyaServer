//! CLAP HTSAT-unfused uses 48 kHz float PCM and a periodic Hann window.
use super::{File, MediaInput, Process, dsp, inference, probe};
use anyhow::{Context, Result, ensure};
use rustfft::{FftPlanner, num_complex::Complex32};
use std::{f32::consts::TAU, path::PathBuf};

pub(super) const WIDTH: usize = 512;
const RATE: usize = 48_000;
const CLIP: usize = RATE * 10;
const FRAME: usize = 1024;
const HOP: usize = 480;
const BANDS: usize = 64;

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
    let mut ffmpeg = Process::new("ffmpeg");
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
            "aresample=48000:filter_size=128:cutoff=0.97,atrim=start_sample={offset}:end_sample={}",
            offset + CLIP
        ))
        .args(["-ac", "1", "-f", "f32le", "pipe:1"]);
    let bytes = probe::output(ffmpeg, (CLIP * 4) as u64).await;
    input.reached()?;
    let bytes = bytes?.context("CLAP audio decode failed")?;
    ensure!(
        !bytes.is_empty()
            && bytes.len() % 4 == 0
            && (bytes.len() / 4).abs_diff(expected) <= RATE / 10,
        "incomplete CLAP audio window"
    );
    Ok(bytes)
}

fn mel(bytes: &[u8]) -> Vec<f32> {
    // Repeat only complete copies and leave the final partial copy silent.
    let samples = bytes.as_chunks::<4>().0;
    let mut pcm = vec![0.; CLIP];
    for chunk in pcm.chunks_exact_mut(samples.len()) {
        for (x, bytes) in chunk.iter_mut().zip(samples) {
            *x = f32::from_le_bytes(*bytes);
        }
    }
    let fft = FftPlanner::new().plan_fft_forward(FRAME);
    let hann: Vec<_> = (0..FRAME)
        .map(|i| 0.5 - 0.5 * (TAU * i as f32 / FRAME as f32).cos())
        .collect();
    let bank = dsp::mel_bank(BANDS, FRAME, RATE, 50., 14_000.);
    let mut frame = [Complex32::default(); FRAME];
    let mut features = Vec::with_capacity((CLIP / HOP + 1) * BANDS);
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

pub(super) async fn audio(file: &File, analyzed_ms: u64, dir: PathBuf) -> Result<Vec<f32>> {
    let input = file.input().await?;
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
    for start in starts(samples) {
        clips.push(window(&input, start, samples.min(CLIP)).await?);
    }
    tokio::task::spawn_blocking(move || {
        let windows: Vec<_> = clips.iter().map(|clip| mel(clip)).collect();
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
    fn short_audio_repeats_then_pads_with_silence() {
        let tone: Vec<_> = (0..3 * RATE)
            .flat_map(|i| (TAU * 440. * i as f32 / RATE as f32).sin().to_le_bytes())
            .collect();
        let features = mel(&tone);
        assert_eq!(features.len(), 1001 * 64);
        // Frame 1 still includes 32 reflected samples. Compare interior frames.
        assert_eq!(
            &features[2 * BANDS..3 * BANDS],
            &features[302 * BANDS..303 * BANDS]
        );
        assert!(features[800 * BANDS..801 * BANDS].iter().any(|&v| v > 0.));
        assert!(features[950 * BANDS..].iter().all(|&v| v == -100.));
    }
}
