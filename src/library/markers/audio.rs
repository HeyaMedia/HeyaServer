//! Fingerprint short windows only. Keep the end of a shared sequence inside
//! the match so an unrelated scene after the credits is never included.
use super::{Episode, Marker};
use crate::library::probe;
use anyhow::{Context, Result, ensure};
use rusty_chromaprint::{Configuration, Fingerprinter, match_fingerprints};
use sqlx::PgPool;
use std::{collections::HashSet, path::Path};
use tokio::process::Command;

const VERSION: i32 = 1;
#[derive(sqlx::FromRow)]
pub(super) struct Signature {
    opening: Vec<i32>,
    ending: Vec<i32>,
    tail_ms: i64,
}

async fn window(path: &Path, start: i64, len: i64) -> Result<Vec<i32>> {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            probe::FORMATS,
            "-ss",
            &format!("{:.3}", start as f64 / 1000.),
            "-i",
        ])
        .arg(path)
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
    let bytes = probe::output(ffmpeg, 14 << 20)
        .await?
        .context("audio unavailable")?;
    ensure!(bytes.len() >= 22050, "missing audio");
    tokio::task::spawn_blocking(move || {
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

pub(super) async fn signature(pool: &PgPool, episode: &Episode) -> Result<(Signature, bool)> {
    let source = &episode.source;
    let path = source.checked().await?;
    if let Some(record)=sqlx::query_as("SELECT opening,ending,tail_ms FROM episode_signature WHERE file_id=$1 AND stamp=$2 AND version=$3")
        .bind(episode.id).bind(&source.stamp).bind(VERSION).fetch_optional(pool).await?{
        return Ok((record,true));
    }
    let duration = episode.duration_ms();
    let opening = window(&path, 0, (duration / 4).min(600_000)).await?;
    let tail_ms = duration - (duration / 10 + 120_000).min(360_000).min(duration / 3);
    let ending = window(&path, tail_ms, duration - tail_ms).await?;
    ensure!(source.checked().await? == path, "source changed");
    let stored=sqlx::query("INSERT INTO episode_signature(file_id,stamp,version,opening,ending,tail_ms)
        SELECT id,stamp,$3,$4,$5,$6 FROM library_file WHERE id=$1 AND stamp=$2 AND missing_since IS NULL AND NOT retired
        ON CONFLICT(file_id) DO UPDATE SET stamp=excluded.stamp,version=excluded.version,opening=excluded.opening,
        ending=excluded.ending,tail_ms=excluded.tail_ms")
        .bind(episode.id).bind(&source.stamp).bind(VERSION).bind(&opening).bind(&ending).bind(tail_ms).execute(pool).await?;
    ensure!(stored.rows_affected() == 1, "source changed");
    Ok((
        Signature {
            opening,
            ending,
            tail_ms,
        },
        false,
    ))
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
