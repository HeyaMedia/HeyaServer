//! Why the sound of a song cannot be measured. A job that got nothing from a
//! file asks here once. The answer stays with the content of the file, so that
//! neither this job nor another one tries it again.
use std::process::Stdio;

use anyhow::{Context, Result};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt};
use uuid::Uuid;

use super::{
    enough, reached,
    steps::{self, ALL, Sound, Step},
};
use crate::library::{
    inventory::Source,
    probe,
    volume::{self, MediaInput, Purpose},
};

/// What gets nothing either when one of these does: the ends of a song start
/// from its loudness.
pub const LOUDNESS: &[&Step] = &[&steps::LOUDNESS, &steps::EDGES, &steps::BEATS];
pub const FINGERPRINT: &[&Step] = &[&steps::FINGERPRINT];
pub const ANALYSIS: &[&Step] = &[&steps::LEVELS, &steps::STYLES, &steps::CLAP];

const RATE: usize = 16_000;
/// The part of a song that is looked at, in seconds. The analysis reads as much.
const READ: usize = 600;
/// A fingerprint needs a little less than this.
const SHORT: f64 = 3.0;

/// Failures that can come from the sound of a file. Any other one is a fault of
/// the server, its models or its storage, and stays a failure.
fn of_the_sound(error: &anyhow::Error) -> bool {
    const SAID: [&str; 7] = [
        "audio decode failed",
        "loudness measurement failed",
        "audio too short for Chromaprint",
        "need at least half a second of audio",
        "no audible signal",
        "incomplete CLAP audio window",
        "unknown duration",
    ];
    if error.is::<probe::Stopped>() || volume::unreachable(error) {
        return false;
    }
    let said = format!("{error:#}");
    SAID.iter().any(|sign| said.contains(sign))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Silent,
    Short,
    Partly,
    Unreadable,
}

impl Verdict {
    fn name(self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Short => "short",
            Self::Partly => "partly",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Take a failure that the sound of the file explains as the result of the
/// work. False: nothing explains it, so it stays a failure.
pub async fn explains(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    part: &[&Step],
    error: &anyhow::Error,
) -> Result<bool> {
    if !of_the_sound(error) {
        return Ok(false);
    }
    let source = {
        let mut conn = pool.acquire().await?;
        Source::load(&mut conn, file).await?
    };
    let Some(source) = source.filter(|source| source.stamp == stamp) else {
        return Ok(false);
    };
    let checked = source.checked(pool, Purpose::Playback).await?;
    let input = checked.input().await?;
    let look = look(&input).await?;
    input.whole()?;
    let duration: Option<i64> =
        sqlx::query_scalar("SELECT duration_ms FROM library_files WHERE id=$1")
            .bind(file)
            .fetch_optional(pool)
            .await?
            .flatten();
    let expected = duration.filter(|ms| *ms > 0).map(|ms| ms as f64 / 1000.0);
    let Some(verdict) = judge(&look, expected) else {
        return Ok(false);
    };
    let reason = matches!(verdict, Verdict::Partly | Verdict::Unreadable)
        .then(|| words(&look.said))
        .flatten();
    let mut tx = pool.begin().await?;
    let noted = sqlx::query(
        "INSERT INTO steps (family,parts,done_at,file_id,stamp,result,decoded_ms,reason)
         SELECT 'diagnosis','{}',now(),id,content_stamp,$3,$4,$5 FROM library_files
         WHERE id=$1 AND content_stamp=$2
         ON CONFLICT (file_id) WHERE family='diagnosis' DO UPDATE SET stamp=excluded.stamp,result=excluded.result,
             decoded_ms=excluded.decoded_ms,reason=excluded.reason,done_at=now()",
    )
    .bind(file)
    .bind(stamp)
    .bind(verdict.name())
    .bind((look.sound.len() * 1000 / RATE) as i64)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    // Too little of the song is left for any other step.
    let sound: Vec<&Step> = ALL
        .into_iter()
        .filter(|step| step.sound != Sound::None)
        .collect();
    let steps = if verdict == Verdict::Unreadable {
        &sound[..]
    } else {
        part
    };
    steps::unfit(&mut tx, file, stamp, steps).await?;
    tx.commit().await?;
    tracing::info!(target: "heya::sonic::unmeasured", file_id=%file, step=part[0].name, result=verdict.name(), reason, "nothing to measure");
    Ok(noted.rows_affected() == 1)
}

/// All that FFmpeg gets from a file, and what it says meanwhile.
struct Look {
    sound: Vec<i16>,
    said: String,
    ended_well: bool,
}

async fn look(input: &MediaInput) -> Result<Look> {
    let mut ffmpeg = crate::background::tool("ffmpeg");
    ffmpeg
        .args([
            "-max_error_rate",
            super::DAMAGED,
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
        .args(["-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-t"])
        .arg(READ.to_string())
        .args(["-f", "s16le", "pipe:1"]);
    let limit = std::time::Duration::from_secs(90);
    let _turn = crate::background::turn(limit).await;
    let mut child = ffmpeg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start media tool")?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let (out, err) = (out.context("no output")?, err.context("no log")?);
    let run = async {
        let (sound, said) = tokio::try_join!(first(out, (READ + 1) * RATE * 2), first(err, 8192))?;
        anyhow::Ok((sound, said, child.wait().await?))
    };
    let (sound, said, status) = tokio::time::timeout(limit, run)
        .await
        .context("media tool timed out")??;
    // After a signal FFmpeg exits with 255, or with no code, and reports no error.
    if said.is_empty() && matches!(status.code(), None | Some(255)) {
        return Err(probe::Stopped.into());
    }
    let sound = sound.as_chunks::<2>().0;
    Ok(Look {
        sound: sound.iter().copied().map(i16::from_le_bytes).collect(),
        said: String::from_utf8_lossy(&said).into_owned(),
        ended_well: status.success(),
    })
}

/// The beginning of what a program writes. The rest is read too, or the program
/// would wait for ever.
async fn first(mut from: impl AsyncRead + Unpin, most: usize) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    (&mut from).take(most as u64).read_to_end(&mut kept).await?;
    tokio::io::copy(&mut from, &mut tokio::io::sink()).await?;
    Ok(kept)
}

/// What a look says about the file. None: nothing is wrong with it, or the
/// storage may be at fault.
fn judge(look: &Look, expected: Option<f64>) -> Option<Verdict> {
    const STORAGE: [&str; 6] = [
        "Input/output error",
        "Connection",
        "timed out",
        "No such file",
        "Permission denied",
        "Stale file handle",
    ];
    if STORAGE.iter().any(|sign| look.said.contains(sign)) {
        return None;
    }
    if look.sound.is_empty() {
        let data = [
            "Invalid data",
            "matches no streams",
            "not contain any stream",
        ];
        let at_fault = look.ended_well || data.iter().any(|sign| look.said.contains(sign));
        return at_fault.then_some(Verdict::Unreadable);
    }
    let seconds = look.sound.len() as f64 / RATE as f64;
    let whole = expected.map(|all| all.min(READ as f64));
    if whole.is_none_or(|all| reached(seconds, all)) {
        // A complaint about a name tag behind the music changes nothing here.
        if seconds < SHORT {
            return Some(Verdict::Short);
        }
        if quiet(&look.sound) {
            return Some(Verdict::Silent);
        }
        return (!look.said.is_empty()).then_some(Verdict::Partly);
    }
    Some(if enough(seconds, whole.unwrap_or(seconds)) {
        Verdict::Partly
    } else {
        Verdict::Unreadable
    })
}

/// Too quiet for the analysis, which wants a hundredth of a second above -60 dB,
/// or for the loudness, which starts at -70 LUFS over 0.4 seconds.
fn quiet(sound: &[i16]) -> bool {
    let above = |window: usize, least: f32| {
        sound.chunks(window).any(|part| {
            let sum: f32 = part.iter().map(|s| (f32::from(*s) / 32768.).powi(2)).sum();
            (sum / part.len() as f32).sqrt() >= least
        })
    };
    !above(RATE / 100, 0.001) || !above(RATE * 2 / 5, 0.0004)
}

/// The first complaint of FFmpeg, which is the cause of the others. A line with
/// a path is left out, for it names the file.
fn words(said: &str) -> Option<String> {
    said.lines()
        .map(|line| {
            let mut rest = line.trim();
            // "[flac @ 0x55a3d5c005c0] invalid sync code"
            while let Some((_, after)) = rest
                .strip_prefix('[')
                .and_then(|inner| inner.split_once("] "))
            {
                rest = after.trim_start();
            }
            rest
        })
        .find(|line| !line.is_empty() && !line.contains(['/', '\\']))
        .map(|line| line.chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: usize, height: i16) -> Vec<i16> {
        (0..seconds * RATE)
            .map(|n| if n % 40 < 20 { height } else { -height })
            .collect()
    }

    fn said(sound: Vec<i16>, said: &str, expected: f64) -> Option<Verdict> {
        let look = Look {
            sound,
            said: said.into(),
            ended_well: true,
        };
        judge(&look, Some(expected))
    }

    #[test]
    fn silence_and_short_songs_are_no_damage() {
        assert_eq!(said(tone(10, 0), "", 10.0), Some(Verdict::Silent));
        assert_eq!(said(tone(10, 9), "", 10.0), Some(Verdict::Silent));
        assert_eq!(said(tone(1, 9000), "", 1.0), Some(Verdict::Short));
        // A click between silence is too short for a loudness.
        let mut click = tone(10, 0);
        click[..160].fill(60);
        assert_eq!(said(click, "", 10.0), Some(Verdict::Silent));
    }

    #[test]
    fn a_song_without_a_fault_stays_a_failure_of_the_server() {
        assert_eq!(said(tone(10, 9000), "", 10.0), None);
        assert_eq!(said(vec![], "Input/output error", 10.0), None);
        assert_eq!(said(tone(5, 9000), "Connection reset by peer", 10.0), None);
    }

    #[test]
    fn a_damaged_song_says_how_much_is_left() {
        let bad = "invalid sync code";
        assert_eq!(said(tone(40, 9000), bad, 200.0), Some(Verdict::Partly));
        assert_eq!(said(tone(29, 9000), bad, 200.0), Some(Verdict::Unreadable));
        assert_eq!(said(tone(10, 9000), bad, 10.0), Some(Verdict::Partly));
        assert_eq!(said(vec![], "", 200.0), Some(Verdict::Unreadable));
    }

    #[test]
    fn the_reason_is_the_first_complaint_and_names_no_file() {
        let log = "Error opening input file /music/The Paper Boats/01 - Harbor.mp3.\n\
                   [in#0 @ 0x55e2ad70b600] [mp3 @ 0x1] invalid start code\nInvalid data found";
        assert_eq!(words(log).as_deref(), Some("invalid start code"));
        assert_eq!(words(""), None);
    }

    #[test]
    fn only_failures_of_the_sound_are_looked_at() {
        let fault = |text: &'static str| of_the_sound(&anyhow::anyhow!(text));
        assert!(fault("CLAP audio decode failed"));
        assert!(!fault("model_setup_failed") && !fault("source changed"));
        assert!(!of_the_sound(&probe::Stopped.into()));
    }
}
