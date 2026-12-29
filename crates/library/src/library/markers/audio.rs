//! Fingerprint short windows only. Keep the end of a shared sequence inside
//! the match so an unrelated scene after the credits is never included.
use super::{Episode, Marker, cache::Cache};
use crate::library::probe;
use crate::library::volume::{self, MediaInput, Purpose};
use anyhow::{Context, Result, ensure};
use rusty_chromaprint::{Configuration, Fingerprinter, match_fingerprints};
use sqlx::PgPool;
use std::{collections::HashSet, ffi::OsStr, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

/// One window decodes up to ten minutes of audio, and reads the video between
/// it. Network storage needs far longer for that than a probe.
const DECODE_LIMIT: Duration = Duration::from_secs(600);

pub(super) struct Signature {
    pub(super) opening: Vec<i32>,
    pub(super) ending: Vec<i32>,
    pub(super) tail_ms: i64,
}

/// The sound of one part of an episode. A broken packet fails it. The second
/// reading, `damaged`, takes what decodes, with silence for the rest, so that
/// what follows keeps its place.
async fn window(input: &MediaInput, start: i64, len: i64, damaged: bool) -> Result<Vec<i32>> {
    let mut ffmpeg = crate::background::tool("ffmpeg");
    if damaged {
        ffmpeg.args(["-max_error_rate", "1"]);
    } else {
        ffmpeg.arg("-xerror");
    }
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-ss",
            &format!("{:.3}", start as f64 / 1000.),
            "-i",
        ])
        .arg(input)
        .args(if damaged {
            &["-af", "aresample=async=1:first_pts=0"][..]
        } else {
            &[]
        })
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-ac",
            "1",
            "-ar",
            "11025",
            "-t",
            &format!("{:.3}", len as f64 / 1000.),
            "-f",
            "s16le",
            "pipe:1",
        ]);
    let bytes = decode(ffmpeg, input.as_ref()).await?;
    if damaged && bytes.len() < 22050 {
        return Ok(Vec::new());
    }
    ensure!(bytes.len() >= 22050, "missing audio");
    crate::background::compute(move || {
        let config = Configuration::preset_test2();
        let mut fp = Fingerprinter::new(&config);
        fp.start(11025, 1)?;
        for chunk in bytes.chunks(64 * 1024) {
            let pcm: Vec<_> = chunk
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect();
            fp.consume(&pcm);
        }
        fp.finish();
        Ok(fp.fingerprint().iter().map(|&v| v as i32).collect())
    })
    .await?
}

/// Run ffmpeg and keep the end of what it reports, so that a failure says why.
pub(super) async fn decode(mut ffmpeg: Command, input: &OsStr) -> Result<Vec<u8>> {
    let _turn = crate::background::turn(DECODE_LIMIT).await;
    let mut child = ffmpeg
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run ffmpeg from PATH")?;
    let mut stdout = child.stdout.take().context("missing audio output")?;
    let mut stderr = child.stderr.take().context("missing error output")?;
    let mut bytes = Vec::new();
    let mut report = Vec::new();
    let status = tokio::time::timeout(DECODE_LIMIT, async {
        let audio = async {
            (&mut stdout).take(14 << 20).read_to_end(&mut bytes).await?;
            // Never let a full pipe stall the decoder.
            tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await
        };
        let errors = async {
            let mut chunk = [0; 4096];
            loop {
                let read = stderr.read(&mut chunk).await?;
                if read == 0 {
                    return std::io::Result::Ok(());
                }
                report.extend_from_slice(&chunk[..read]);
                report.drain(..report.len().saturating_sub(600));
            }
        };
        tokio::try_join!(audio, errors)?;
        child.wait().await
    })
    .await
    .context("decoding timed out")??;
    // The input can be an address that grants access to the file.
    let report = String::from_utf8_lossy(&report).replace(&*input.to_string_lossy(), "<input>");
    ensure!(status.success(), "ffmpeg {status}: {}", report.trim());
    Ok(bytes)
}

pub(super) async fn signature(pool: &PgPool, episode: &Episode) -> Result<(Signature, bool)> {
    let volume = volume::for_path(pool, episode.library_path_id, Purpose::Scan).await?;
    let path = Path::new(&episode.path);
    let file = volume.checked(path, &episode.content_stamp).await?;
    let duration = episode.duration_ms;
    let tail_ms = duration - (duration / 10 + 120_000).min(360_000).min(duration / 3);
    let cache = Cache::new(episode);
    if let Some(signature) = cache.load(tail_ms).await {
        return Ok((signature, true));
    }

    let input = file.input().await?;
    let mut parts = [
        (0, (duration / 4).min(600_000)),
        (tail_ms, duration - tail_ms),
    ]
    .map(|(start, len)| (start, len, Vec::new()));
    for (start, len, points) in &mut parts {
        let mut read = window(&input, *start, *len, false).await;
        // Storage that went away is no damage.
        input.reached()?;
        if let Err(error) = read {
            tracing::debug!(target: "heya::library::markers::audio", file_id=%episode.id, %error, "read damaged episode audio as far as it decodes");
            read = window(&input, *start, *len, true).await;
            input.reached()?;
        }
        *points = read?;
    }
    let [(.., opening), (.., ending)] = parts;
    ensure!(!opening.is_empty() || !ending.is_empty(), "missing audio");
    ensure!(
        volume.checked(path, &episode.content_stamp).await?.target() == file.target(),
        "source changed"
    );
    let signature = Signature {
        opening,
        ending,
        tail_ms,
    };
    cache.save(&signature).await;
    Ok((signature, false))
}

// Long flat stretches, e.g. silence or a fixed test tone, can otherwise
// outscore a song. Check both the full window and the matched subsection.
fn varied(values: &[u32]) -> bool {
    values.len() >= 80 && values.iter().collect::<HashSet<_>>().len() >= 40
}

pub(super) fn compare(a: &Signature, b: &Signature) -> Vec<(Marker, Marker)> {
    let config = Configuration::preset_test2();
    let mut matches = Vec::new();
    for (kind, left, right, offset, other) in [
        ("intro", &a.opening, &b.opening, 0, 0),
        ("credits", &a.ending, &b.ending, a.tail_ms, b.tail_ms),
    ] {
        let x: Vec<_> = left.iter().map(|&v| v as u32).collect();
        let y: Vec<_> = right.iter().map(|&v| v as u32).collect();
        if !varied(&x) || !varied(&y) {
            continue;
        }
        let Ok(spans) = match_fingerprints(&x, &y, &config) else {
            continue;
        };
        let Some(span) = spans
            .into_iter()
            .filter(|s| {
                s.score <= 4.0
                    && (12.0..=180.0).contains(&s.duration(&config))
                    && s.items_count * 10 < 9 * x.len().min(y.len())
                    && varied(&x[s.offset1..s.offset1 + s.items_count])
                    && varied(&y[s.offset2..s.offset2 + s.items_count])
            })
            .max_by_key(|s| s.items_count)
        else {
            continue;
        };
        let delay = config.delay() as f32 / config.sample_rate() as f32;
        let marker = |base: i64, start: f32, end: f32| Marker {
            kind: kind.to_string(),
            origin: "chromaprint".into(),
            start_ms: base + ((start + delay / 2.) * 1000.).round() as i64,
            end_ms: base + ((end + delay / 2.) * 1000.).round() as i64,
        };
        matches.push((
            marker(offset, span.start1(&config), span.end1(&config)),
            marker(other, span.start2(&config), span.end2(&config)),
        ));
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_empty_flat_and_duplicate_windows() {
        for values in [
            vec![],
            vec![1; 900],
            (0..600).map(|x: i32| x.wrapping_mul(1057681823)).collect(),
        ] {
            let sig = Signature {
                opening: values.clone(),
                ending: values,
                tail_ms: 100_000,
            };
            assert!(compare(&sig, &sig).is_empty());
        }
    }
}
