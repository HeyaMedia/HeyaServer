use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

pub(crate) use music::{LimitedFile, MAX_LYRICS, embedded_lyrics};
mod music;

pub(crate) const FORMATS: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,asf,mpegts,mpeg,ogg,mp3,flac,wav,aac,aiff";
const BASE_TAGS: &str = "title,artist,album_artist,album,date,disc,track,musicbrainz_artistid,musicbrainz_albumartistid,musicbrainz_albumid,musicbrainz_releasegroupid,musicbrainz_trackid";
const BOOK_TAGS: &str = "author,narrator,publisher,edition,isbn,asin,openlibrary,openlibrary_work,language,";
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

pub async fn output(mut command: Command, limit: u64) -> Result<Option<Vec<u8>>> {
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
    tokio::time::timeout(Duration::from_secs(15), async {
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

// Decode a short sample of the first real video and audio streams. Cover
// images are not video. This does not certify the rest of the file.
pub async fn verify(path: &Path) -> Result<bool> {
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-threads",
            "2",
            "-i",
        ])
        .arg(path)
        .args([
            "-map", "0:V:0?", "-map", "0:a:0?", "-t", "0.25", "-f", "null", "-",
        ]);
    Ok(output(command, 1024)
        .await
        .context("run ffmpeg from PATH")?
        .is_some())
}

// The caller must pass a checked local file, including for a mounted share.
pub(crate) async fn read_path(path: &Path, size_bytes: u64) -> Result<Value> {
    if size_bytes < 16 {
        return Ok(json!({"error":"invalid_media"}));
    }
    let audio = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| super::inventory::audio_extension(&ext.to_ascii_lowercase()));
    let mut command = Command::new("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-show_entries",
            &fields(audio),
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
    let Some(output) = output(command, 4 << 20)
        .await
        .context("run ffprobe from PATH")?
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
                if BOOK_TAGS.split_terminator(',').any(|allowed| allowed == key)
                    && let Some(text) = value.as_str().filter(|s| s.len() <= 256 && !s.contains('\0'))
                {
                    book.insert(key, json!(text));
                }
            }
        }
        if !book.is_empty() {
            value["book"] = Value::Object(book);
        }
        music::inspect(path, &mut value).await;
    }
    Ok(value)
}
