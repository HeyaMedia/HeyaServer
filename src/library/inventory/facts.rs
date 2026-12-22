//! File facts shared by the scanner, catalog and playback. The probe document
//! is reconstructed for existing callers from scalar details, streams and segments.
use std::collections::HashMap;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::library::Kind;
pub(crate) use crate::library::sidecar::Hints;

mod details;

#[derive(Debug)]
pub(crate) struct FileFacts {
    pub probe: Value,
    pub companions: Value,
    pub hints: Option<Hints>,
    document: bool,
    chapter_ordinals: Vec<i32>,
}

#[derive(sqlx::FromRow)]
struct FileRow {
    id: Uuid,
    kind: Kind,
    class: String,
    status: String,
    container: Option<String>,
    duration_ms: Option<i64>,
    inspected: bool,
    rescan_needed: bool,
    last_error: Option<String>,
}

impl FileRow {
    fn facts(self) -> FileFacts {
        let mut probe = if matches!(self.class.as_str(), "primary" | "extra") {
            if self.inspected {
                json!({"inspector": 2})
            } else {
                json!({"pending": true})
            }
        } else {
            json!({})
        };
        if self.rescan_needed {
            probe["rescan_required"] = json!(true);
        }
        if self.kind == Kind::Books {
            put(&mut probe, "format", self.container);
            if self.status == "encrypted" {
                probe["encrypted"] = json!(true);
            }
        } else if let Some(container) = self.container {
            probe["format"]["format_name"] = json!(container);
        }
        if let Some(duration) = self.duration_ms {
            probe["format"]["duration"] = json!(seconds(duration));
        }
        if self.inspected
            && self.status == "error"
            && matches!(self.class.as_str(), "primary" | "extra")
        {
            put(&mut probe, "error", self.last_error);
        }
        FileFacts {
            probe,
            companions: json!([]),
            hints: None,
            document: self.kind == Kind::Books,
            chapter_ordinals: Vec::new(),
        }
    }
}

/// Loads existing file IDs in bounded batches. Missing rows are absent from
/// the result. Call with the same connection used for the caller's file query.
pub(crate) async fn load(
    conn: &mut PgConnection,
    file_ids: &[Uuid],
) -> Result<HashMap<Uuid, FileFacts>> {
    let mut result = HashMap::with_capacity(file_ids.len());
    for ids in file_ids.chunks(512) {
        let files = sqlx::query_as::<_, FileRow>(
            "SELECT f.id,l.kind,f.class,f.status,f.container,f.duration_ms,
                    f.probed_at IS NOT NULL inspected,f.rescan_needed,f.last_error
             FROM library_files f JOIN library_paths p ON p.id=f.library_path_id
             JOIN libraries l ON l.id=p.library_id WHERE f.id=ANY($1) AND l.removed_at IS NULL",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        for file in files {
            result.insert(file.id, file.facts());
        }
        let streams = sqlx::query_as::<_, Stream>(
            "SELECT file_id,stream_index,kind,codec,language,title,channels,width,height,
                    bitrate_bps,hdr,color_transfer,color_primaries,is_default,is_forced,
                    gapless_delay_samples,gapless_padding_samples,track_gain_db,album_gain_db
             FROM file_streams WHERE file_id=ANY($1) AND source='embedded' ORDER BY file_id,stream_index",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        for stream in streams {
            if let Some(facts) = result.get_mut(&stream.file_id) {
                append(&mut facts.probe["streams"], stream.dto());
            }
        }
        let segments = sqlx::query_as::<_, (Uuid, i32, Option<String>, i64, i64)>(
            "SELECT file_id,ordinal,title,start_ms,end_ms FROM file_segments
             WHERE file_id=ANY($1) AND kind IN ('chapter','audiobook_chapter') ORDER BY file_id,ordinal",
        )
        .bind(ids)
        .fetch_all(&mut *conn)
        .await?;
        for (id, index, title, start, end) in segments {
            if let Some(facts) = result.get_mut(&id) {
                let mut chapter =
                    json!({"id": index, "start_time": seconds(start), "end_time": seconds(end)});
                put(&mut chapter["tags"], "title", title);
                facts.chapter_ordinals.push(index);
                append(&mut facts.probe["chapters"], chapter);
            }
        }
        details::load(conn, ids, &mut result).await?;
        for Association {
            file_id: id,
            path,
            language,
            forced,
            ..
        } in associations(conn, ids).await?
        {
            if let Some(facts) = result.get_mut(&id)
                && !facts
                    .companions
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v["path"] == path))
            {
                let mut asset = json!({"path":path});
                put(&mut asset, "language", language);
                if forced {
                    asset["forced"] = json!(true);
                }
                append(&mut facts.companions, asset);
            }
        }
    }
    Ok(result)
}

#[derive(sqlx::FromRow)]
pub(in crate::library) struct Association {
    file_id: Uuid,
    pub asset_id: Uuid,
    pub path: String,
    pub hint_ready: bool,
    language: Option<String>,
    forced: bool,
}

/// Resolve each recorded observation within the media file's own root.
pub(in crate::library) async fn associations(
    conn: &mut PgConnection,
    file_ids: &[Uuid],
) -> Result<Vec<Association>> {
    if file_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        "SELECT m.id file_id,a.id asset_id,a.path,
                a.class='sidecar' AND a.status='ok' AND a.probed_at IS NOT NULL AND NOT a.rescan_needed hint_ready,
                s.language,coalesce(s.is_forced,false) forced
         FROM library_files m
         JOIN library_files_details p ON p.file_id=m.id AND p.key='companion_path'
         JOIN library_files_details stamp ON stamp.file_id=m.id AND stamp.key='companion_stamp'
           AND stamp.ordinal=p.ordinal
         JOIN library_files a ON a.library_path_id=m.library_path_id AND a.path=p.value
           AND a.content_stamp=stamp.value AND a.status<>'missing' AND a.class IN ('sidecar','artwork')
         LEFT JOIN file_streams s ON s.file_id=m.id AND s.source='sidecar' AND s.external_path=a.path
         WHERE m.id=ANY($1) AND m.status<>'missing'
         ORDER BY m.id,p.ordinal,s.stream_index",
    )
    .bind(file_ids)
    .fetch_all(conn)
    .await?)
}

#[derive(sqlx::FromRow)]
struct Stream {
    file_id: Uuid,
    stream_index: i32,
    kind: String,
    codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    channels: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
    bitrate_bps: Option<i64>,
    hdr: bool,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    is_default: bool,
    is_forced: bool,
    gapless_delay_samples: Option<i64>,
    gapless_padding_samples: Option<i64>,
    track_gain_db: Option<f32>,
    album_gain_db: Option<f32>,
}

impl Stream {
    fn inspect(id: Uuid, value: &Value, audio_streams: usize, probe: &Value) -> Option<Self> {
        let kind = value["codec_type"].as_str()?;
        if !matches!(kind, "video" | "audio" | "subtitle") {
            return None;
        }
        let tags = &value["tags"];
        let transfer = text(&value["color_transfer"]);
        let gain = |mode: &str| {
            let scopes = [tags, &probe["music"]["tags"], &probe["format"]["tags"]];
            let scopes = if audio_streams == 1 {
                &scopes[..]
            } else {
                &scopes[..1]
            };
            let number = |name: &str| {
                scopes.iter().find_map(|tags| {
                    let v = tag(tags, name)?;
                    let v = v.as_str().or_else(|| v.get(0)?.as_str())?;
                    v.trim()
                        .trim_end_matches("dB")
                        .trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|v| v.is_finite())
                })
            };
            number(&format!("replaygain_{mode}_gain"))
                .or_else(|| number(&format!("r128_{mode}_gain")).map(|v| v / 256.0 + 5.0))
        };
        Some(Self {
            file_id: id,
            stream_index: nonnegative(&value["index"])?.try_into().ok()?,
            kind: kind.into(),
            codec: text(&value["codec_name"]),
            language: tag(tags, "language").and_then(text),
            title: tag(tags, "title").and_then(text),
            channels: positive(&value["channels"]),
            width: positive(&value["width"]),
            height: positive(&value["height"]),
            bitrate_bps: nonnegative(&value["bit_rate"]),
            hdr: kind == "video"
                && (matches!(transfer.as_deref(), Some("smpte2084" | "arib-std-b67"))
                    || value["side_data_list"]
                        .as_array()
                        .is_some_and(|d| d.iter().any(|x| x.get("dv_profile").is_some()))),
            color_transfer: transfer,
            color_primaries: text(&value["color_primaries"]),
            is_default: value["disposition"]["default"] == 1,
            is_forced: value["disposition"]["forced"] == 1,
            gapless_delay_samples: nonnegative(&value["gapless"]["delay_samples"]),
            gapless_padding_samples: nonnegative(&value["gapless"]["padding_samples"]),
            track_gain_db: (kind == "audio").then(|| gain("track")).flatten(),
            album_gain_db: (kind == "audio").then(|| gain("album")).flatten(),
        })
    }

    fn dto(self) -> Value {
        let mut value = json!({"index":self.stream_index,"codec_type":self.kind,
            "disposition":{"default":u8::from(self.is_default),"forced":u8::from(self.is_forced),"attached_pic":0}});
        put(&mut value, "codec_name", self.codec);
        put(&mut value, "channels", self.channels);
        put(&mut value, "width", self.width);
        put(&mut value, "height", self.height);
        put(
            &mut value,
            "bit_rate",
            self.bitrate_bps.map(|v| v.to_string()),
        );
        put(&mut value, "color_transfer", self.color_transfer);
        put(&mut value, "color_primaries", self.color_primaries);
        put(&mut value["tags"], "language", self.language);
        put(&mut value["tags"], "title", self.title);
        if let Some(delay) = self.gapless_delay_samples {
            value["gapless"] =
                json!({"delay_samples": delay,"padding_samples": self.gapless_padding_samples});
        }
        value
    }
}

/// Replace one observation, preserving identities for matching streams and chapters.
/// The caller checks authorization and the content stamp while holding the
/// library and file write locks in its transaction. Workflow flags belong to
/// the caller, which may still need to publish catalog changes.
pub(crate) async fn save_probe(
    conn: &mut PgConnection,
    id: Uuid,
    kind: Kind,
    probe: &Value,
) -> Result<()> {
    let format = if kind == Kind::Books {
        &probe["format"]
    } else {
        &probe["format"]["format_name"]
    };
    let status = if probe["encrypted"] == true {
        "encrypted"
    } else if probe.get("error").is_some() {
        "error"
    } else {
        "ok"
    };
    sqlx::query(
        "UPDATE library_files SET probed_at=clock_timestamp(),container=$2,duration_ms=$3,
                 status=$4,last_error=$5 WHERE id=$1",
    )
    .bind(id)
    .bind(text(format))
    .bind(milliseconds(&probe["format"]["duration"]))
    .bind(status)
    .bind(text(&probe["error"]))
    .execute(&mut *conn)
    .await?;
    let source = probe["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let audio_count = source.iter().filter(|v| v["codec_type"] == "audio").count();
    let mut streams: Vec<_> = source
        .iter()
        .filter_map(|v| Stream::inspect(id, v, audio_count, probe))
        .collect();
    streams.sort_unstable_by_key(|s| s.stream_index);
    streams.dedup_by_key(|s| s.stream_index);
    let indices: Vec<_> = streams.iter().map(|s| s.stream_index).collect();
    sqlx::query("DELETE FROM file_streams WHERE file_id=$1 AND source='embedded' AND NOT stream_index=ANY($2)")
        .bind(id).bind(indices).execute(&mut *conn).await?;
    for batch in streams.chunks(512) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO file_streams (file_id,stream_index,kind,codec,language,title,channels,width,height,
                bitrate_bps,hdr,color_transfer,color_primaries,is_default,is_forced,
                gapless_delay_samples,gapless_padding_samples,track_gain_db,album_gain_db) ",
        );
        query.push_values(batch, |mut row, s| {
            row.push_bind(s.file_id)
                .push_bind(s.stream_index)
                .push_bind(&s.kind)
                .push_bind(&s.codec)
                .push_bind(&s.language)
                .push_bind(&s.title)
                .push_bind(s.channels)
                .push_bind(s.width)
                .push_bind(s.height)
                .push_bind(s.bitrate_bps)
                .push_bind(s.hdr)
                .push_bind(&s.color_transfer)
                .push_bind(&s.color_primaries)
                .push_bind(s.is_default)
                .push_bind(s.is_forced)
                .push_bind(s.gapless_delay_samples)
                .push_bind(s.gapless_padding_samples)
                .push_bind(s.track_gain_db)
                .push_bind(s.album_gain_db);
        });
        query.push(" ON CONFLICT (file_id,source,stream_index,external_path) DO UPDATE SET
            kind=excluded.kind,codec=excluded.codec,language=excluded.language,title=excluded.title,
            channels=excluded.channels,width=excluded.width,height=excluded.height,bitrate_bps=excluded.bitrate_bps,
            hdr=excluded.hdr,color_transfer=excluded.color_transfer,color_primaries=excluded.color_primaries,
            is_default=excluded.is_default,is_forced=excluded.is_forced,gapless_delay_samples=excluded.gapless_delay_samples,
            gapless_padding_samples=excluded.gapless_padding_samples,track_gain_db=excluded.track_gain_db,album_gain_db=excluded.album_gain_db");
        query.build().execute(&mut *conn).await?;
    }
    save_chapters(conn, id, kind, probe).await?;
    details::save_probe(conn, id, kind, probe).await?;
    Ok(())
}

async fn save_chapters(conn: &mut PgConnection, id: Uuid, kind: Kind, probe: &Value) -> Result<()> {
    let kind = if kind == Kind::Audiobooks {
        "audiobook_chapter"
    } else {
        "chapter"
    };
    let chapters: Vec<_> = probe["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(ordinal, v)| {
            let start = milliseconds(&v["start_time"])?;
            let end = milliseconds(&v["end_time"])?;
            (start < end).then(|| (ordinal as i32, text(&v["tags"]["title"]), start, end))
        })
        .collect();
    let ordinals: Vec<_> = chapters.iter().map(|v| v.0).collect();
    sqlx::query(
        "DELETE FROM file_segments WHERE file_id=$1 AND kind IN ('chapter','audiobook_chapter')
                 AND (kind<>$2 OR NOT ordinal=ANY($3))",
    )
    .bind(id)
    .bind(kind)
    .bind(ordinals)
    .execute(&mut *conn)
    .await?;
    for batch in chapters.chunks(512) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO file_segments (file_id,kind,ordinal,title,start_ms,end_ms) ",
        );
        query.push_values(batch, |mut row, (ordinal, title, start, end)| {
            row.push_bind(id)
                .push_bind(kind)
                .push_bind(ordinal)
                .push_bind(title)
                .push_bind(start)
                .push_bind(end);
        });
        query.push(
            " ON CONFLICT (file_id,kind,ordinal) DO UPDATE SET
            title=excluded.title,start_ms=excluded.start_ms,end_ms=excluded.end_ms",
        );
        query.build().execute(&mut *conn).await?;
    }
    Ok(())
}

pub(in crate::library) use details::save_hints;

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.contains('\0'))
        .map(str::to_owned)
}

fn tag<'a>(tags: &'a Value, key: &str) -> Option<&'a Value> {
    tags.as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn nonnegative(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| *v >= 0)
}

fn positive(value: &Value) -> Option<i32> {
    let v = i32::try_from(nonnegative(value)?).ok()?;
    (v > 0).then_some(v)
}

fn milliseconds(value: &Value) -> Option<i64> {
    let v = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    let ms = (v * 1000.0).round();
    (0.0..i64::MAX as f64).contains(&ms).then_some(ms as i64)
}

fn seconds(ms: i64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

fn put(value: &mut Value, key: &str, data: Option<impl Serialize>) {
    if let Some(data) = data {
        value[key] = json!(data);
    }
}

fn append(value: &mut Value, data: Value) {
    if let Some(items) = value.as_array_mut() {
        items.push(data);
    } else {
        *value = Value::Array(vec![data]);
    }
}
