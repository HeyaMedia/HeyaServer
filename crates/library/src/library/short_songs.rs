//! Songs whose file is much shorter than the matched record.
//!
//! Nothing here changes a media file. The length of the record is kept with the
//! song as `record_length_ms`. For the songs on the list, the end of the file is
//! read once per content stamp: `ending` on the file holds what was found, and
//! `short_hidden` the stamp of a file that an administrator hid.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    inventory::Source,
    probe,
    volume::{self, MediaInput, Purpose},
};
use crate::{
    metadata::{PROVIDER_ORDINAL, checks},
    rounds,
};

use ::server::library::short_songs::*;
/// Read the ends of listed files, one at a time.
pub async fn check_endings(pool: &PgPool) -> Result<()> {
    // Files that could not be opened wait for the next start of the worker.
    let mut skipped = HashSet::new();
    loop {
        if let Err(error) = check_round(pool, &mut skipped).await {
            tracing::warn!(target: "heya::library::short_songs", %error, "could not list short songs");
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

async fn check_round(pool: &PgPool, skipped: &mut HashSet<Uuid>) -> sqlx::Result<()> {
    let round = rounds::begin(pool, "short_songs", 1).await?;
    let retries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM steps WHERE family='check' AND step=$1 AND due_at<=now()",
    )
    .bind(UNREACHED)
    .fetch_all(pool)
    .await?;
    let songs = [round.songs.as_slice(), &retries].concat();
    let listed = candidates(pool, None, Some(&songs)).await?;
    let files: Vec<Uuid> = listed.iter().map(|row| row.file_id).collect();
    drop_endings(pool, &songs, &files).await?;
    for row in listed {
        if row.ending().is_some() || skipped.contains(&row.file_id) {
            continue;
        }
        if let Err(error) = check(pool, &row).await {
            let reason = format!("{error:#}");
            if volume::unreachable(&error) {
                let again = [(row.id, String::new())];
                checks::save(pool, UNREACHED, &again, Duration::from_secs(3600)).await?;
            } else {
                skipped.insert(row.file_id);
                sqlx::query(
                    "INSERT INTO library_files_details(file_id,key,ordinal,value)
                     SELECT id,$2,0,$3 FROM library_files WHERE id=$1
                     ON CONFLICT(file_id,key,ordinal) DO UPDATE SET value=excluded.value",
                )
                .bind(row.file_id)
                .bind(FAILED)
                .bind(format!("{} {}", chrono::Utc::now().to_rfc3339(), row.stamp))
                .execute(pool)
                .await?;
            }
            tracing::warn!(target: "heya::library::short_songs", file_id=%row.file_id, %reason, "could not check how a song ends");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Those that were reached this time are done with.
    sqlx::query(
        "DELETE FROM steps WHERE family='check' AND step=$1 AND due_at<=now() AND entity_id=ANY($2)",
    )
    .bind(UNREACHED)
    .bind(&retries)
    .execute(pool)
    .await?;
    round.finish(pool).await
}

/// Forget what was read of the files of `songs` that are not on the list. A
/// file that is being rescanned, or that several songs share, keeps it.
async fn drop_endings(pool: &PgPool, songs: &[Uuid], listed: &[Uuid]) -> sqlx::Result<()> {
    // It starts from the few rows that hold an ending, so their keys are written
    // as `library_files_details_endings` names them: ENDING and FAILED.
    sqlx::query(
        "DELETE FROM library_files_details d USING library_files f,entity_files x
         WHERE d.file_id=f.id AND d.key IN ('ending','ending_failed')
             AND f.status='ok' AND NOT f.rescan_needed
             AND x.file_id=f.id AND x.entity_id IN (SELECT unnest($1::uuid[]))
             AND d.file_id NOT IN (SELECT unnest($2::uuid[]))
             AND NOT EXISTS (SELECT FROM entity_files o
                 WHERE o.file_id=f.id AND o.entity_id<>x.entity_id)",
    )
    .bind(songs)
    .bind(listed)
    .execute(pool)
    .await?;
    Ok(())
}

async fn check(pool: &PgPool, row: &Candidate) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let Some(source) = Source::load(&mut conn, row.file_id)
        .await?
        .filter(|source| source.stamp == row.stamp)
    else {
        return Ok(());
    };
    drop(conn);
    let file = source.checked(pool, Purpose::Playback).await?;
    let input = file.input().await?;
    let ending = match read_end(&input, row.duration_ms).await? {
        Some(true) => "abrupt",
        Some(false) => "quiet",
        None => "unreadable",
    };
    // The answer belongs to this file version only.
    source.checked(pool, Purpose::Playback).await?;
    sqlx::query(
        "INSERT INTO library_files_details(file_id,key,ordinal,value)
         SELECT id,$2,0,$3 FROM library_files WHERE id=$1 AND content_stamp=$4
         ON CONFLICT(file_id,key,ordinal) DO UPDATE SET value=excluded.value",
    )
    .bind(row.file_id)
    .bind(ENDING)
    .bind(format!("{ending}:{}", row.stamp))
    .bind(&row.stamp)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM library_files_details WHERE file_id=$1 AND key=$2")
        .bind(row.file_id)
        .bind(FAILED)
        .execute(pool)
        .await?;
    Ok(())
}

const RATE: usize = 8_000;
/// How much of the end is read.
const WINDOW: usize = 30;

/// Whether the file stops while it is still loud. None when FFmpeg reads nothing.
async fn read_end(input: &MediaInput, duration_ms: i64) -> Result<Option<bool>> {
    if let Some(samples) = decode(input, true).await?
        && samples.len() >= RATE
    {
        return Ok(Some(abrupt(&samples)));
    }
    // A seek can find nothing in a file whose audio stops far before the length
    // in its header. Read it from the start.
    let Some(samples) = decode(input, false).await? else {
        return Ok(None);
    };
    let read_ms = samples.len() as i64 * 1000 / RATE as i64;
    if read_ms * 10 < duration_ms * 9 {
        return Ok(Some(true));
    }
    Ok(Some(abrupt(
        &samples[samples.len().saturating_sub(RATE * WINDOW)..],
    )))
}

async fn decode(input: &MediaInput, end_only: bool) -> Result<Option<Vec<i16>>> {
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
        "1",
    ]);
    if end_only {
        ffmpeg.arg("-sseof").arg(format!("-{WINDOW}"));
    }
    ffmpeg.arg("-i").arg(input).args([
        "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
    ]);
    // Room for two hours of samples.
    let bytes = probe::output(ffmpeg, 128 << 20).await;
    // A song that breaks off because the storage went away is not cut short.
    input.reached()?;
    let bytes = bytes.context("could not read the audio")?;
    Ok(bytes.map(|bytes| {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect()
    }))
}

/// The last 200 ms against the loud parts of the window: the level that nine of
/// ten 100 ms blocks stay under. A fade or silence is far below it.
fn abrupt(samples: &[i16]) -> bool {
    fn rms(samples: &[i16]) -> f64 {
        let sum: f64 = samples.iter().map(|&s| f64::from(s).powi(2)).sum();
        (sum / samples.len().max(1) as f64).sqrt()
    }
    let decibels = |level: f64| 20.0 * (level.max(1.0) / 32_768.0).log10();
    let mut blocks: Vec<f64> = samples
        .as_chunks::<{ RATE / 10 }>()
        .0
        .iter()
        .map(|block| rms(block))
        .collect();
    blocks.sort_by(f64::total_cmp);
    let Some(&loud) = blocks.get(blocks.len() * 9 / 10) else {
        return false;
    };
    let last = decibels(rms(&samples[samples.len().saturating_sub(RATE / 5)..]));
    last >= -50.0 && last - decibels(loud) >= -20.0
}

const MARKER: &str = "record_length_fill";
const BATCH: i64 = 50;

/// Give songs matched before lengths were stored the length from their saved
/// record. It asks the metadata service for nothing. The server setting
/// `record_length_fill` holds the last song done, then `done`.
pub async fn fill_record_lengths(pool: &PgPool) -> Result<()> {
    loop {
        match fill(pool).await {
            Ok(true) => tokio::time::sleep(Duration::from_millis(200)).await,
            Ok(false) => return std::future::pending().await,
            Err(error) => {
                tracing::warn!(target: "heya::library::short_songs", %error, "could not fill record lengths");
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
    }
}

async fn fill(pool: &PgPool) -> Result<bool> {
    let marker: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(MARKER)
            .fetch_optional(pool)
            .await?;
    if marker.as_deref() == Some("done") {
        return Ok(false);
    }
    let after = marker
        .and_then(|value| Uuid::parse_str(&value).ok())
        .unwrap_or_default();
    let songs: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT e.id,m.document_key FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.id>$1 AND e.kind='track' AND m.document_key IS NOT NULL
         ORDER BY e.id LIMIT $2",
    )
    .bind(after)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    for (id, key) in &songs {
        // An unreadable record is replaced, length included, by its next refresh.
        match crate::metadata::document(key).await {
            Ok(document) => store(pool, *id, key, &document).await?,
            Err(error) => {
                tracing::warn!(target: "heya::library::short_songs", %id, %error, "could not read a saved record")
            }
        }
    }
    let next = songs
        .last()
        .map_or_else(|| "done".into(), |(id, _)| id.to_string());
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(MARKER)
    .bind(next)
    .execute(pool)
    .await?;
    Ok(!songs.is_empty())
}

async fn store(pool: &PgPool, id: Uuid, key: &str, document: &Value) -> Result<()> {
    let detail = &document["record"]["detail"]["data"];
    let length = detail["duration_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .map(|ms| ("record_length_ms", ms.to_string()));
    let version = detail["disambiguation"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.contains('\0'))
        .map(|text| ("record_version", text.to_owned()));
    let (keys, values): (Vec<_>, Vec<_>) = length.into_iter().chain(version).unzip();
    if keys.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    // A newer record wrote its own length while this one was read.
    let current: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM entity_metadata WHERE entity_id=$1 AND document_key=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO entities_details(entity_id,key,ordinal,value)
         SELECT $1,v.key,$4,v.value FROM unnest($2::text[],$3::text[]) v(key,value)
         ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(keys)
    .bind(values)
    .bind(PROVIDER_ORDINAL)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod dropout_tests {
    use std::{path::Path, sync::Arc};

    use axum::body::Bytes;
    use futures_util::future::BoxFuture;

    use super::*;
    use crate::library::volume::{
        Entry, Error, Handle, Identity, Opened, Remote, Stat, Volume, unreachable,
    };

    /// Storage that reads a file up to `limit` bytes and then goes away.
    struct Breaking {
        inner: Arc<dyn Remote>,
        limit: u64,
    }

    struct Half(Arc<dyn Handle>, u64);

    impl Handle for Half {
        fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
            if offset + len as u64 > self.1 {
                let gone = std::io::ErrorKind::ConnectionReset;
                return Box::pin(async move { Err(Error::Unreachable(gone.into())) });
            }
            self.0.read_at(offset, len)
        }
    }

    impl Remote for Breaking {
        fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
            self.inner.list(dir)
        }
        fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
            self.inner.stat(path)
        }
        fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
            Box::pin(async move {
                let (handle, stat) = self.inner.open(path).await?;
                Ok((Arc::new(Half(handle, self.limit)) as Arc<dyn Handle>, stat))
            })
        }
        fn stamp(&self, path: &Path, stat: &Stat) -> String {
            self.inner.stamp(path, stat)
        }
        fn object_key(&self, stat: &Stat) -> Option<String> {
            self.inner.object_key(stat)
        }
        fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
            self.inner.identity()
        }
    }

    /// Mono 16-bit silence, about 47 seconds.
    fn wave() -> Vec<u8> {
        let data = 4_u32 << 20;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend((36 + data).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16_u32.to_le_bytes());
        bytes.extend([1, 0, 1, 0]);
        bytes.extend(44_100_u32.to_le_bytes());
        bytes.extend(88_200_u32.to_le_bytes());
        bytes.extend([2, 0, 16, 0]);
        bytes.extend(b"data");
        bytes.extend(data.to_le_bytes());
        bytes.resize(44 + data as usize, 0);
        bytes
    }

    async fn open(root: &Path, name: &str, limit: u64) -> crate::library::volume::File {
        let Volume::Remote(inner) = Volume::fixture(root) else {
            panic!("the fixture reads as network storage");
        };
        let volume = Volume::Remote(Arc::new(Breaking { inner, limit }));
        let path = Path::new(name);
        let stat = volume.stat(path).await.unwrap();
        let stamp = volume.stamp(path, &stat);
        volume.checked(path, &stamp).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn storage_that_goes_away_is_not_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        // Links in the temporary directory would lead outside the root.
        let root = dir.path().canonicalize().unwrap();
        for name in ["probed.wav", "decoded.wav", "whole.wav"] {
            std::fs::write(root.join(name), wave()).unwrap();
        }
        std::fs::write(root.join("broken.wav"), [7; 4096]).unwrap();

        let file = open(&root, "probed.wav", 20).await;
        let error = probe::read(&file).await.unwrap_err();
        assert!(unreachable(&error), "{error:#}");

        // The check of a short song keeps nothing when this fails.
        let file = open(&root, "decoded.wav", 2 << 20).await;
        let input = file.input().await.unwrap();
        let error = decode(&input, false).await.unwrap_err();
        assert!(unreachable(&error), "{error:#}");

        let file = open(&root, "whole.wav", u64::MAX).await;
        let input = file.input().await.unwrap();
        assert!(decode(&input, false).await.unwrap().is_some());

        // A program that never got at the file says nothing about it.
        let file = open(&root, "broken.wav", u64::MAX).await;
        let unread = file.input().await.unwrap().reached().unwrap_err();
        assert!(unreachable(&unread.into()));
        let file = open(&root, "broken.wav", u64::MAX).await;
        let read = probe::read(&file).await.unwrap();
        assert_eq!(read["error"], "invalid_media");
    }
}
