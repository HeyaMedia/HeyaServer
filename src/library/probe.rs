use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

pub(crate) use music::{LimitedFile, MAX_LYRICS, embedded_lyrics};
mod music;

use super::volume::{File, MediaInput};

pub(crate) const FORMATS: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,asf,mpegts,mpeg,ogg,mp3,flac,wav,aac,aiff";
const BASE_TAGS: &str = "title,artist,album_artist,album,date,disc,track,musicbrainz_artistid,musicbrainz_albumartistid,musicbrainz_albumid,musicbrainz_releasegroupid,musicbrainz_trackid";
const BOOK_TAGS: &str = "author,narrator,publisher,edition,isbn,isbn10,isbn13,asin,openlibrary,openlibrary_work,language,description,synopsis,";
const STREAM_FIELDS: &str = "index,codec_type,codec_name,codec_tag_string,profile,level,width,height,field_order,sample_aspect_ratio,display_aspect_ratio,pix_fmt,color_range,color_space,color_transfer,color_primaries,bits_per_raw_sample,bits_per_sample,channels,channel_layout,sample_rate,sample_fmt,avg_frame_rate,r_frame_rate,bit_rate,duration";
const FIELDS: &str = concat!(
    "format=format_name,format_long_name,duration,start_time,bit_rate:",
    "chapter=id,start_time,end_time:chapter_tags=title:",
    "stream_side_data=side_data_type,rotation,dv_profile,dv_level:",
    "stream_disposition=default,forced,attached_pic"
);

fn fields(audio: bool) -> String {
    let (extra, gapless_tag, padding_field) = if audio {
        (music::EXTRA, "iTunSMPB,", ",initial_padding")
    } else {
        ("", "", "")
    };
    let books = if audio { BOOK_TAGS } else { "" };
    format!(
        "{FIELDS}:stream={STREAM_FIELDS}{padding_field}:format_tags={books}{gapless_tag}{extra}{BASE_TAGS}:stream_tags=language,{gapless_tag}{extra}{BASE_TAGS}"
    )
}

pub async fn output(command: Command, limit: u64) -> Result<Option<Vec<u8>>> {
    output_with_timeout(command, limit, Duration::from_secs(15)).await
}

pub(crate) async fn output_with_timeout(
    mut command: Command,
    limit: u64,
    budget: Duration,
) -> Result<Option<Vec<u8>>> {
    let _turn = crate::background::turn(budget).await;
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("start media inspector")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing inspector output")?
        .take(limit + 1);
    tokio::time::timeout(unwatched(budget), async {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > limit {
            return Ok(None);
        }
        Ok(child.wait().await?.success().then_some(bytes))
    })
    .await
    .context("media inspection timed out")?
}

/// FFmpeg was told to stop, as a restart or shutdown does. Nothing is wrong
/// with the source.
#[derive(Debug)]
pub(crate) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("media tool was stopped")
    }
}

impl std::error::Error for Stopped {}

/// Where a standstill watch guards the reading, the tool has no limit of its own.
fn unwatched(budget: Duration) -> Duration {
    if super::standstill::watched() {
        Duration::from_secs(7 * 24 * 3600)
    } else {
        budget
    }
}

/// Like [`output_with_timeout`], for work whose failure has to be explained.
/// The error carries the last lines FFmpeg wrote, which can name the source.
pub(crate) async fn output_or_reason(
    mut command: Command,
    limit: u64,
    budget: Duration,
) -> Result<Vec<u8>> {
    let _turn = crate::background::turn(budget).await;
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("start media tool")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing media output")?
        .take(limit + 1);
    let mut stderr = child.stderr.take().context("missing media log")?;
    let budget = unwatched(budget);
    tokio::time::timeout(budget, async {
        let mut bytes = Vec::new();
        let mut log = Vec::new();
        let output = async {
            stdout.read_to_end(&mut bytes).await?;
            anyhow::ensure!(bytes.len() as u64 <= limit, "media output is too large");
            Ok(())
        };
        let errors = async {
            let mut part = [0; 1024];
            loop {
                let n = stderr.read(&mut part).await?;
                if n == 0 {
                    return Ok(());
                }
                log.extend_from_slice(&part[..n]);
                log.drain(..log.len().saturating_sub(2048));
            }
        };
        tokio::try_join!(output, errors)?;
        let status = child.wait().await?;
        if !status.success() {
            // After a signal FFmpeg exits with 255, or with no code, and
            // reports no error.
            if log.is_empty() && matches!(status.code(), None | Some(255)) {
                return Err(Stopped.into());
            }
            let log = String::from_utf8_lossy(&log);
            let mut lines: Vec<_> = log.lines().rev().take(3).collect();
            lines.reverse();
            anyhow::bail!("media tool {status}: {}", lines.join(" | "));
        }
        Ok(bytes)
    })
    .await
    .with_context(|| format!("media tool timed out after {} s", budget.as_secs()))?
}

// Decode a short sample of the first real video and audio streams. Cover
// images are not video. This does not certify the rest of the file.
pub async fn verify(input: &MediaInput) -> Result<bool> {
    let mut command = crate::background::tool("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            FORMATS,
            "-threads",
            "2",
            "-i",
        ])
        .arg(input)
        .args([
            "-map", "0:V:0?", "-map", "0:a:0?", "-t", "0.25", "-f", "null", "-",
        ]);
    let decoded = output(command, 1024).await;
    input.reached()?;
    Ok(decoded.context("run ffmpeg from PATH")?.is_some())
}

pub(crate) async fn read(file: &File) -> Result<Value> {
    if file.size() < 16 {
        return Ok(json!({"error":"invalid_media"}));
    }
    let audio = file
        .target()
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| super::inventory::audio_extension(&ext.to_ascii_lowercase()));
    let input = file.input().await?;
    let mut command = crate::background::tool("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            input.protocols(),
            "-format_whitelist",
            FORMATS,
            "-show_entries",
            &fields(audio),
            "-of",
            "json",
            "-i",
        ])
        .arg(&input);
    // A missing program is `NotFound` too. Keep it apart from a missing file,
    // which reads as a source that changed.
    let output = output(command, 4 << 20).await;
    input.reached()?;
    let Some(output) = output.map_err(|error| anyhow::anyhow!("run ffprobe from PATH: {error}"))?
    else {
        return Ok(json!({"error":"invalid_media"}));
    };
    let Ok::<Value, _>(mut value) = serde_json::from_slice(&output) else {
        return Ok(json!({"error":"invalid_media"}));
    };
    if !value["streams"].as_array().is_some_and(|streams| {
        streams.iter().any(|s| {
            s["codec_type"] == "audio"
                || (s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        })
    }) {
        return Ok(json!({"error":"no_media_stream"}));
    }
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|name, _| matches!(name.as_str(), "format" | "streams" | "chapters"));
    }
    if audio {
        // Keep only edition-level fields before music normalization drops unfamiliar tags.
        let mut book = serde_json::Map::new();
        if let Some(tags) = value["format"]["tags"].as_object() {
            for (name, value) in tags {
                let key = name.to_ascii_lowercase();
                if BOOK_TAGS
                    .split_terminator(',')
                    .any(|allowed| allowed == key)
                    && let Some(text) = value
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
                {
                    if matches!(key.as_str(), "synopsis" | "description") {
                        if text.len() <= 16_384
                            && (key == "description" || !book.contains_key("description"))
                        {
                            book.insert("description".into(), json!(text));
                        }
                    } else if text.len() <= 256 {
                        book.insert(key, json!(text));
                    }
                }
            }
        }
        if !book.is_empty() {
            value["book"] = Value::Object(book);
        }
        music::inspect(file, &mut value).await;
    }
    Ok(value)
}

/// The codec tags that mark Dolby Vision, also in a file that carries none of
/// its data. A query names them with this.
macro_rules! dolby_vision_tags {
    () => {
        "('dvh1','dvhe','dva1','dvav')"
    };
}
pub(crate) use dolby_vision_tags;

pub(crate) fn dolby_vision_tag(tag: &str) -> bool {
    matches!(tag, "dvh1" | "dvhe" | "dva1" | "dvav")
}

/// The Dolby Vision profile of a video stream, or None for any other picture.
/// A stream that only its codec tag marks has profile 0.
pub(crate) fn dolby_vision(stream: &Value) -> Option<u64> {
    stream["side_data_list"]
        .as_array()
        .and_then(|list| list.iter().find_map(|side| side["dv_profile"].as_u64()))
        .or_else(|| stream["dv_profile"].as_u64())
        .or_else(|| {
            stream["codec_tag_string"]
                .as_str()
                .is_some_and(dolby_vision_tag)
                .then_some(0)
        })
}

#[cfg(test)]
mod dolby_vision_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn data_or_a_codec_tag_marks_dolby_vision() {
        let data = json!({"side_data_list": [{"dv_profile": 8}]});
        assert_eq!(dolby_vision(&data), Some(8));
        assert_eq!(dolby_vision(&json!({"dv_profile": 5})), Some(5));
        for tag in ["dvh1", "dvhe", "dva1", "dvav"] {
            assert_eq!(dolby_vision(&json!({"codec_tag_string": tag})), Some(0));
            assert!(dolby_vision_tags!().contains(&format!("'{tag}'")));
        }
        assert_eq!(dolby_vision(&json!({"codec_tag_string": "hvc1"})), None);
    }
}
