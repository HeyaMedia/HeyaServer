//! Per-track measurements that need neither a model nor an embedding.
use super::{
    Mix, album, dsp, mix,
    steps::{self, EDGES, FINGERPRINT, LOUDNESS, State},
    unmeasured,
};
use crate::library::{
    inventory::Source,
    probe,
    volume::{MediaInput, Purpose},
};
use anyhow::{Context, Result, ensure};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgAdvisoryLock};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum Task {
    Loudness,
    Fingerprint,
}

/// Measure a song. One with nothing to measure is no failure, and is not tried
/// again until its file changes.
pub(crate) async fn prepare(
    pool: &PgPool,
    id: Uuid,
    stamp: &str,
    task: Task,
) -> Result<Option<Mix>> {
    let (step, part) = match task {
        Task::Loudness => (&LOUDNESS, unmeasured::LOUDNESS),
        Task::Fingerprint => (&FINGERPRINT, unmeasured::FINGERPRINT),
    };
    if steps::is_unfit(pool, id, step).await? {
        return Ok(None);
    }
    match measure(pool, id, stamp, task).await {
        Err(error) if unmeasured::explains(pool, id, stamp, part, &error).await? => Ok(None),
        Err(error) => {
            steps::failed(pool, id, stamp, &[step], &error).await?;
            Err(error)
        }
        result => result,
    }
}

/// The session guard spans decoding, but no transaction or file row lock does.
/// Whichever task runs first reads the song once for both measurements.
async fn measure(pool: &PgPool, id: Uuid, stamp: &str, task: Task) -> Result<Option<Mix>> {
    let levels = matches!(task, Task::Loudness);
    let lock = PgAdvisoryLock::new(format!("heya:measure:{id}"));
    let mut conn = lock.acquire(pool.acquire().await?).await?;
    #[derive(sqlx::FromRow)]
    struct Saved {
        loudness_lufs: Option<f32>,
        true_peak_dbtp: Option<f32>,
        duration_ms: Option<i64>,
    }
    let row: Option<Saved> = sqlx::query_as(
        "SELECT s.loudness_lufs,s.true_peak_dbtp,f.duration_ms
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
    let lacks = steps::missing(pool, id, &[&LOUDNESS, &FINGERPRINT]).await?;
    let metered = !lacks.iter().any(|step| step.is(&LOUDNESS));
    let printed = !lacks.iter().any(|step| step.is(&FINGERPRINT));
    if (levels && metered) || (!levels && printed) {
        return Ok(saved);
    }
    let Some(source) = Source::load(&mut conn, id)
        .await?
        .filter(|s| s.stamp == stamp)
    else {
        return Ok(None);
    };
    let file = source.checked(pool, Purpose::Playback).await?;
    let input = file.input().await?;
    let mut result = Measurement::default();
    if !metered {
        let pcm = (!printed).then(tempfile::NamedTempFile::new).transpose()?;
        let path = pcm.as_ref().map(|file| (file.path(), PRINTED as u32));
        result.meter = mix::measure(&input, None, row.duration_ms, path).await;
        input.whole()?;
        if let (Some(_), Some((path, _))) = (&result.meter, path) {
            result.fingerprint = print(tokio::fs::read(path).await?).await.ok();
        }
        if result.meter.is_none() && levels {
            result.meter = Some(recover(&input, row.duration_ms).await?);
        }
    }
    if !levels && result.fingerprint.is_none() {
        result.fingerprint = Some(fingerprint(&input, row.duration_ms).await?);
    }
    let current = source.checked(pool, Purpose::Playback).await?;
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
    let mix = result.meter.as_ref().map(|meter| meter.mix).or(saved);
    let measured = result.meter.is_some();
    result.save(&mut tx, id).await?;
    tx.commit().await?;
    // The sweep repeats this if it fails here.
    if measured && album::refresh(pool, id).await.is_err() {
        tracing::warn!(file_id=%id, "could not update album loudness");
    }
    Ok(mix)
}

/// What one decode of a song found. Missing parts leave stored values alone.
#[derive(Default)]
pub(crate) struct Measurement {
    pub(super) meter: Option<mix::Meter>,
    pub(super) fingerprint: Option<Vec<u8>>,
}

/// As in the full Sonic pass, tolerate damaged packets only if FFmpeg reaches
/// the expected duration with a low decode error rate.
async fn recover(input: &MediaInput, duration_ms: Option<i64>) -> Result<mix::Meter> {
    let ms = duration_ms
        .filter(|ms| *ms > 0)
        .context("unknown duration")?;
    let meter = mix::measure(input, Some(ms as f64 / 1000.0), duration_ms, None).await;
    input.whole()?;
    meter.context("loudness measurement failed")
}

const PRINTED: f64 = 120.0;

/// Damaged packets are skipped only if the rest has about the whole length.
async fn fingerprint(input: &MediaInput, duration_ms: Option<i64>) -> Result<Vec<u8>> {
    let mut bytes = opening(input, false).await?;
    if bytes.is_none()
        && let Some(ms) = duration_ms
    {
        let wanted = (ms as f64 / 1000.0).min(PRINTED);
        bytes = opening(input, true)
            .await?
            .filter(|pcm| super::reached(pcm.len() as f64 / 32_000.0, wanted));
    }
    print(bytes.context("audio decode failed")?).await
}

/// The first two minutes as 16 kHz mono samples.
async fn opening(input: &MediaInput, recover: bool) -> Result<Option<Vec<u8>>> {
    let mut ffmpeg = crate::background::tool("ffmpeg");
    if recover {
        ffmpeg.args(["-max_error_rate", super::DAMAGED]);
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
            "-threads",
            "2",
            "-i",
        ])
        .arg(input)
        .args([
            "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", "120", "-f", "s16le",
            "pipe:1",
        ]);
    let bytes = probe::output(ffmpeg, 4 << 20).await;
    input.whole()?;
    bytes
}

async fn print(bytes: Vec<u8>) -> Result<Vec<u8>> {
    crate::background::compute(move || {
        let pcm: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let words = dsp::fingerprint(&pcm)?;
        ensure!(!words.is_empty(), "audio too short for Chromaprint");
        Ok(words)
    })
    .await?
}

impl Measurement {
    /// A concurrent inference or sibling measurement owns the other columns.
    pub(crate) async fn save(self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        let mut ended = Vec::new();
        if let Some(meter) = &self.meter {
            meter.edges.save(conn, id).await?;
            ended.extend([(&LOUDNESS, State::Done), (&EDGES, State::Done)]);
        }
        if self.fingerprint.as_ref().is_some_and(|it| !it.is_empty()) {
            ended.push((&FINGERPRINT, State::Done));
        }
        let (mix, blocks) = self.meter.map(|meter| (meter.mix, meter.blocks)).unzip();
        sqlx::query(
            "INSERT INTO sonic_analysis AS s (file_id, loudness_lufs, true_peak_dbtp,
                                             fingerprint, loudness_blocks)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (file_id) DO UPDATE SET
             loudness_lufs=coalesce(excluded.loudness_lufs,s.loudness_lufs),
             true_peak_dbtp=coalesce(excluded.true_peak_dbtp,s.true_peak_dbtp),
             fingerprint=coalesce(excluded.fingerprint,s.fingerprint),
             loudness_blocks=coalesce(excluded.loudness_blocks,s.loudness_blocks)",
        )
        .bind(id)
        .bind(mix.map(|value| value.integrated_lufs as f32))
        .bind(mix.map(|value| value.true_peak_dbtp as f32))
        .bind(self.fingerprint)
        .bind(blocks)
        .execute(&mut *conn)
        .await?;
        steps::note(conn, id, &ended).await?;
        Ok(())
    }
}
