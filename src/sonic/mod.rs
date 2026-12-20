mod dsp;
mod inference;
mod mix;
pub(crate) use mix::Mix;
mod models;
pub mod queue;
pub use models::VERSION;

use crate::library::probe;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::process::Command as Process;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Download and verify the pinned model files.
    Models,
    /// Queue missing profiles for one music library.
    Queue {
        name: String,
        /// Include this library in scheduled analyses.
        #[arg(long,action=clap::ArgAction::Set)]
        scheduled: Option<bool>,
        /// Retry previously failed or cancelled files.
        #[arg(long)]
        retry: bool,
    },
    /// Report per-library analysis coverage.
    Status,
    /// Analyze one local track without storing the result.
    Analyze { path: PathBuf },
}
pub async fn command(action: Command) -> Result<()> {
    match action {
        Command::Models => {
            crate::cli::json(&json!({"models":models::prepare().await?,"version":models::VERSION}))
        }
        Command::Queue {
            name,
            scheduled,
            retry,
        } => {
            let pool = crate::db::connect().await?;
            crate::db::ready(&pool).await?;
            let id = sqlx::query_scalar("SELECT id FROM library WHERE name=$1 AND kind='music'")
                .bind(name)
                .fetch_one(&pool)
                .await
                .context("unknown music library")?;
            let mut tx = pool.begin().await?;
            let queued = queue::request(&pool, &mut tx, id, scheduled, retry).await?;
            tx.commit().await?;
            crate::cli::json(&json!({"queued":queued,"library_id":id}))
        }
        Command::Status => {
            let pool = crate::db::connect().await?;
            crate::db::ready(&pool).await?;
            crate::cli::json(&status(&pool).await?)
        }
        Command::Analyze { path } => {
            let mut profile = analyze(&path).await?;
            profile.details["dimensions"] = json!(profile.vector.len());
            profile.details["fingerprint_words"] = json!(profile.fingerprint.len() / 4);
            crate::cli::json(&profile.details)
        }
    }
}

struct Profile {
    details: Value,
    vector: Vec<f32>,
    fingerprint: Vec<u8>,
}

async fn decode(path: &Path, recover: bool) -> Result<Option<Vec<u8>>> {
    let mut ffmpeg = Process::new("ffmpeg");
    if recover {
        ffmpeg.args(["-max_error_rate", "0.001"]);
    } else {
        ffmpeg.arg("-xerror");
    }
    ffmpeg
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            probe::FORMATS,
            "-threads",
            "2",
            "-i",
        ])
        .arg(path)
        .args([
            "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t", "600", "-f", "s16le",
            "pipe:1",
        ]);
    probe::output(ffmpeg, 20 << 20).await
}

fn complete_audio(duration: f64, bytes: usize) -> bool {
    // At 16 kHz, mono s16le has 32,000 bytes per second. Allow for
    // encoder padding and the resampler's final partial buffer.
    duration.is_finite()
        && duration > 0.0
        && (bytes as f64 / 32_000.0 - duration.min(600.0)).abs() <= 0.1
}

async fn analyze(path: &Path) -> Result<Profile> {
    let path = path.canonicalize()?;
    let (bytes, recovered) = match decode(&path, false).await? {
        Some(bytes) => (bytes, None),
        None => {
            // Some files have a malformed packet after their final audio
            // frame. Require both a low error rate and the expected length.
            let info = probe::read_path(&path, tokio::fs::metadata(&path).await?.len()).await?;
            let duration = info["format"]["duration"]
                .as_str()
                .and_then(|v| v.parse::<f64>().ok())
                .context("audio decode failed")?;
            let bytes = decode(&path, true)
                .await?
                .filter(|data| complete_audio(duration, data.len()))
                .context("audio decode failed")?;
            (bytes, Some(duration))
        }
    };
    ensure!(bytes.len() >= 16000, "need at least half a second of audio");
    let dir = if inference::loaded() {
        models::directory()?
    } else {
        models::prepare().await.context("model_setup_failed")?
    };
    let mut profile = tokio::task::spawn_blocking(move || -> Result<Profile> {
        let samples: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        drop(bytes);
        let (mut details, fingerprint) = dsp::features(&samples)?;
        if recovered.is_some() {
            details["recovered_audio"] = json!(true);
        }
        let patches = dsp::patches(&samples);
        let (vector, predicted) = inference::analyze(&dir, &patches)?;
        details["model"] = json!(models::VERSION);
        details["inference"] = predicted;
        Ok(Profile {
            details,
            vector,
            fingerprint,
        })
    })
    .await??;
    profile.details["mix"] = json!(mix::measure(&path, recovered).await);
    Ok(profile)
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct ProviderTiming {
    verified: bool,
    /// Median time per batch in microseconds.
    us: Option<u64>,
    /// Lowest cosine similarity to the CPU output across the eight windows.
    cosine: Option<f32>,
    error: Option<String>,
}

#[derive(serde::Serialize, schemars::JsonSchema, sqlx::FromRow)]
pub struct SonicLibrary {
    library_id: uuid::Uuid,
    name: String,
    scheduled: bool,
    pending: bool,
    eligible: i64,
    analyzed: i64,
    failed: i64,
    queued: i64,
    mean_ms: Option<f64>,
    latest_provider: Option<String>,
    #[schemars(with = "Option<std::collections::BTreeMap<String,ProviderTiming>>")]
    latest_timings: Option<Value>,
}

pub async fn status(pool: &sqlx::PgPool) -> Result<Vec<SonicLibrary>> {
    Ok(sqlx::query_as("WITH profiles AS (
        SELECT DISTINCT s.library_id,s.stamp,p.job_id,p.finished_at,p.elapsed_ms,
            coalesce(j.state IN ('available','scheduled','running','retryable','pending'),false) AS active
        FROM sonic_source s LEFT JOIN sonic_profile p ON p.stamp=s.stamp AND p.version=$1
        LEFT JOIN river_job j ON j.id=p.job_id
    ) SELECT l.id AS library_id,l.name,l.sonic scheduled,l.sonic_pending pending,
        count(q.stamp) eligible,count(q.finished_at) analyzed,
        count(q.job_id) FILTER (WHERE q.finished_at IS NULL AND NOT q.active) failed,
        count(q.job_id) FILTER (WHERE q.active) queued,
        avg(q.elapsed_ms)::float8 mean_ms,
        last.details#>>'{inference,provider}' AS latest_provider,
        last.details#>'{inference,timings}' AS latest_timings
        FROM library l LEFT JOIN profiles q ON q.library_id=l.id
        LEFT JOIN sonic_profile last ON last.job_id=(SELECT job_id FROM profiles WHERE library_id=l.id
        AND finished_at IS NOT NULL ORDER BY finished_at DESC LIMIT 1)
        WHERE l.kind='music' GROUP BY l.id,last.job_id,last.details ORDER BY l.name")
        .bind(VERSION).fetch_all(pool).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_needs_the_expected_audio_length() {
        assert!(complete_audio(347.297959, 11_113_536));
        assert!(complete_audio(700.0, 600 * 32_000));
        assert!(!complete_audio(140.0, 139 * 32_000));
        assert!(!complete_audio(42.0, 44 * 32_000));
        assert!(!complete_audio(f64::INFINITY, 600 * 32_000));
        assert!(!complete_audio(f64::NAN, 1));
    }
}
