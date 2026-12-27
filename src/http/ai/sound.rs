//! Makes a performance ready to play: without the silence around it, as loud as
//! every other one, and small.
use std::{process::Stdio, time::Duration};

use axum::body::Bytes;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use super::Trouble;

/// Samples in a second, in one channel.
pub(super) const RATE: u32 = 24_000;
/// Below this it is the noise of a silent studio.
const QUIET: u16 = 150;
/// A frame of a twentieth of a second.
const FRAME: usize = RATE as usize / 20;
/// How loud speech is, and the highest peak.
const LOUD: f64 = 0.079;
const PEAK: f64 = 0.89;
const PATIENCE: Duration = Duration::from_secs(20);

pub(super) fn audible(samples: &[i16]) -> bool {
    samples.iter().any(|one| one.unsigned_abs() > QUIET)
}

pub(super) fn length_ms(samples: &[i16]) -> i64 {
    samples.len() as i64 * 1_000 / i64::from(RATE)
}

/// Cut the silence at both ends, and bring it to the usual loudness.
pub(super) fn ready(samples: &[i16]) -> Vec<i16> {
    let heard = |frame: &[i16]| audible(frame);
    let Some(from) = samples.chunks(FRAME).position(heard) else {
        return Vec::new();
    };
    let to = samples.chunks(FRAME).rposition(heard).unwrap_or(from) + 1;
    // A breath before it, and room for the last sound to end.
    let from = from.saturating_sub(2) * FRAME;
    let to = ((to + 5) * FRAME).min(samples.len());
    let samples = &samples[from..to];
    let value = |one: &i16| f64::from(*one) / 32_768.0;
    // Pauses do not make a voice quieter.
    let powers: Vec<f64> = samples
        .chunks(FRAME)
        .map(|frame| frame.iter().map(|one| value(one).powi(2)).sum::<f64>() / frame.len() as f64)
        .filter(|power| *power > 0.0001)
        .collect();
    let highest = samples
        .iter()
        .map(|one| value(one).abs())
        .fold(0.0, f64::max);
    if powers.is_empty() || highest == 0.0 {
        return samples.to_vec();
    }
    let loud = (powers.iter().sum::<f64>() / powers.len() as f64).sqrt();
    let gain = (LOUD / loud).min(PEAK / highest).clamp(0.25, 4.0);
    samples
        .iter()
        .map(|one| (f64::from(*one) * gain).round() as i16)
        .collect()
}

pub(super) async fn mp3(samples: &[i16]) -> Result<Bytes, Trouble> {
    let input: Vec<u8> = samples.iter().flat_map(|one| one.to_le_bytes()).collect();
    let made = timeout(PATIENCE, encode(input)).await;
    match made {
        Ok(Ok(sound)) if !sound.is_empty() => Ok(sound.into()),
        Ok(Err(error)) => {
            tracing::warn!(%error, "could not encode what the radio host said");
            Err(Trouble::Failed)
        }
        _ => Err(Trouble::Failed),
    }
}

async fn encode(input: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "s16le"])
        .args(["-ar", &RATE.to_string(), "-ac", "1", "-i", "pipe:0"])
        .args(["-c:a", "libmp3lame", "-b:a", "80k", "-f", "mp3", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let (Some(mut to), Some(mut from)) = (ffmpeg.stdin.take(), ffmpeg.stdout.take()) else {
        return Err(std::io::ErrorKind::BrokenPipe.into());
    };
    let mut sound = Vec::new();
    let write = async move {
        to.write_all(&input).await?;
        to.shutdown().await
    };
    let (written, read) = tokio::join!(write, from.read_to_end(&mut sound));
    written?;
    read?;
    if !ffmpeg.wait().await?.success() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(sound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_goes_and_every_voice_is_as_loud() {
        let quiet = vec![20_i16; RATE as usize];
        let tone = |high: f64| -> Vec<i16> {
            (0..RATE)
                .map(|n| (f64::from(n) * 0.05).sin().mul_add(high, 0.0) as i16)
                .collect()
        };
        let loud = |samples: &[i16]| {
            let sum: f64 = samples.iter().map(|one| f64::from(*one).powi(2)).sum();
            (sum / samples.len() as f64).sqrt() / 32_768.0
        };
        for high in [1_500.0, 6_000.0, 12_000.0] {
            let made = ready(&[quiet.clone(), tone(high), quiet.clone()].concat());
            let ms = length_ms(&made);
            assert!((1_200..=1_500).contains(&ms), "{ms}");
            let middle = &made[FRAME * 4..FRAME * 16];
            assert!((loud(middle) - LOUD).abs() < 0.003, "{}", loud(middle));
        }
        assert!(ready(&quiet).is_empty());
    }

    #[tokio::test]
    async fn it_becomes_an_mp3() {
        let tone: Vec<i16> = (0..RATE).map(|n| (n % 200) as i16 * 50).collect();
        let sound = mp3(&tone).await.unwrap();
        assert!((6_000..20_000).contains(&sound.len()), "{}", sound.len());
    }
}
