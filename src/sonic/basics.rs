//! Per-track measurements that need neither a model nor an embedding.
use super::{Mix, dsp, mix};
use crate::library::{
    inventory::Source,
    probe,
    volume::{MediaInput, Purpose},
};
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgAdvisoryLock};
use tokio::process::Command;
use uuid::Uuid;

pub(super) const VERSION: &str = "measurements-v1";

#[derive(Clone, Copy)]
pub(crate) enum Task {
    Loudness,
    Fingerprint,
}

/// The session guard spans decoding, but no transaction or file row lock does.
pub(crate) async fn prepare(
    pool: &PgPool,
    id: Uuid,
    stamp: &str,
    task: Task,
) -> Result<Option<Mix>> {
    let levels = matches!(task, Task::Loudness);
    let lock = PgAdvisoryLock::new(format!("heya:measure:{id}:{levels}"));
    let mut conn = lock.acquire(pool.acquire().await?).await?;
    #[derive(sqlx::FromRow)]
    struct Saved {
        loudness_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        printed: bool,
        duration_ms: Option<i64>,
    }
    let row: Option<Saved> = sqlx::query_as(
        "SELECT s.loudness_lufs,s.true_peak_dbtp,coalesce(octet_length(s.fingerprint)>0,false) printed,
                f.duration_ms
         FROM library_files f JOIN libraries l ON l.id=f.library_id
         LEFT JOIN sonic_analysis s ON s.file_id=f.id
         WHERE f.id=$1 AND f.content_stamp=$2 AND l.kind='music' AND l.removed_at IS NULL
           AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
           AND f.probed_at IS NOT NULL AND EXISTS (SELECT FROM file_streams a
             WHERE a.file_id=f.id AND a.kind='audio' AND a.source='embedded')",
    )
    .bind(id)
    .bind(stamp)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let saved = Mix::from_levels(row.loudness_lufs, row.true_peak_dbtp);
    if (levels && saved.is_some()) || (!levels && row.printed) {
        return Ok(saved);
    }
    let Some(source) = Source::load(&mut conn, id)
        .await?
        .filter(|s| s.stamp == stamp)
    else {
        return Ok(None);
    };
    let file = source.checked(&mut *conn, Purpose::Playback).await?;
    let input = file.input().await?;
    let result = match task {
        Task::Loudness => loudness(&input, row.duration_ms).await?,
        Task::Fingerprint => fingerprint(&input).await?,
    };
    let current = source.checked(&mut *conn, Purpose::Playback).await?;
    ensure!(current.target() == file.target(), "source changed");
    let mut tx = conn.begin().await?;
    let valid: Option<Uuid> = sqlx::query_scalar(
        "SELECT f.id FROM library_files f JOIN libraries l ON l.id=f.library_id
         WHERE f.id=$1 AND f.content_stamp=$2 AND l.kind='music' AND l.removed_at IS NULL
           AND f.class='primary' AND f.status='ok' AND NOT f.rescan_needed FOR UPDATE OF f",
    )
    .bind(id)
    .bind(stamp)
    .fetch_optional(&mut *tx)
    .await?;
    if valid.is_none() {
        return Ok(None);
    }
    let mix = match &result {
        Measurement::Loudness(value) => Some(*value),
        Measurement::Fingerprint(_) => None,
    };
    result.save(&mut tx, id).await?;
    tx.commit().await?;
    Ok(mix)
}

pub(crate) enum Measurement {
    Loudness(Mix),
    Fingerprint(Vec<u8>),
}

async fn loudness(input: &MediaInput, duration_ms: Option<i64>) -> Result<Measurement> {
    if let Some(levels) = mix::measure(input, None).await {
        return Ok(Measurement::Loudness(levels));
    }
    // As in the full Sonic pass, tolerate a damaged trailing packet only if
    // FFmpeg reaches the expected duration with a low decode error rate.
    let ms = duration_ms
        .filter(|ms| *ms > 0)
        .context("unknown duration")?;
    let levels = mix::measure(input, Some(ms as f64 / 1000.0))
        .await
        .context("loudness measurement failed")?;
    Ok(Measurement::Loudness(levels))
}

pub(crate) async fn fingerprint(input: &MediaInput) -> Result<Measurement> {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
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
            "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", "120", "-f", "s16le",
            "pipe:1",
        ]);
    let bytes = probe::output(ffmpeg, 4 << 20)
        .await?
        .context("audio decode failed")?;
    tokio::task::spawn_blocking(move || {
        let pcm: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let words = dsp::fingerprint(&pcm)?;
        ensure!(!words.is_empty(), "audio too short for Chromaprint");
        Ok(Measurement::Fingerprint(words))
    })
    .await?
}

impl Measurement {
    /// A concurrent inference or sibling measurement owns the other columns.
    pub(crate) async fn save(self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        let (mix, fingerprint) = match self {
            Self::Loudness(mix) => (Some(mix), None),
            Self::Fingerprint(words) => (None, Some(words)),
        };
        sqlx::query(
            "INSERT INTO sonic_analysis AS s (file_id, model_version, loudness_lufs, true_peak_dbtp, fingerprint)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (file_id) DO UPDATE SET
             loudness_lufs=coalesce(excluded.loudness_lufs,s.loudness_lufs),
             true_peak_dbtp=coalesce(excluded.true_peak_dbtp,s.true_peak_dbtp),
             fingerprint=coalesce(excluded.fingerprint,s.fingerprint)",
        )
        .bind(id)
        .bind(VERSION)
        .bind(mix.map(|value| value.integrated_lufs as f32))
        .bind(mix.map(|value| value.true_peak_dbtp as f32))
        .bind(fingerprint)
        .execute(conn)
        .await?;
        Ok(())
    }
}
