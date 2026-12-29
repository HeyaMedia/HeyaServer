//! Storage for scalar inspection details that do not have a typed column.
use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::keys::{Key, Scope};

use super::{FileFacts, Hints, Kind, append};

const NFO_FIELDS: &[&str] = &[
    "kind",
    "title",
    "original_title",
    "show_title",
    "year",
    "artist",
    "album_artist",
    "season",
    "plot",
    "rating_imdb",
];
const NFO_IDS: &[&str] = &[
    "tmdb",
    "imdb",
    "tvdb",
    "anidb",
    "tvmaze",
    "musicbrainz_album",
    "musicbrainz_release_group",
    "musicbrainz_artist",
    "musicbrainz_track",
    "itunes_album",
    "itunes_artist",
    "deezer_album",
];
const FORMAT_FIELDS: &[(&str, &str)] = &[
    ("format_long_name", "long_name"),
    ("start_time", "start_time"),
    ("bit_rate", "bit_rate"),
];
const STREAM_FIELDS: &[&str] = &[
    "codec_tag_string",
    "profile",
    "level",
    "field_order",
    "sample_aspect_ratio",
    "display_aspect_ratio",
    "pix_fmt",
    "color_range",
    "color_space",
    "bits_per_raw_sample",
    "bits_per_sample",
    "channel_layout",
    "sample_rate",
    "sample_fmt",
    "avg_frame_rate",
    "r_frame_rate",
    "duration",
];
// Only these stream facts have columns. Other tags, including rotation,
// keep their keys and ordinal in file_details.
const STREAM_COLUMNS: &[&str] = &[
    "attached_pic",
    "avg_frame_rate",
    "bits_per_raw_sample",
    "bits_per_sample",
    "channel_layout",
    "codec_tag_string",
    "color_range",
    "color_space",
    "display_aspect_ratio",
    "duration",
    "dv_level",
    "dv_profile",
    "field_order",
    "level",
    "pix_fmt",
    "profile",
    "r_frame_rate",
    "sample_aspect_ratio",
    "sample_fmt",
    "sample_rate",
    "tag_title",
    "hdr10plus",
];
const BOOK_TEXT: &[&str] = &[
    "version",
    "reader",
    "title",
    "author",
    "language",
    "identifier",
    "publisher",
    "date",
    "direction",
    "series",
    "issue",
    "year",
    "manga",
    "subject",
    "description",
    "creator",
    "reader_unavailable",
];
const BOOK_AUDIO: &[&str] = &[
    "author",
    "narrator",
    "publisher",
    "edition",
    "isbn",
    "isbn10",
    "isbn13",
    "description",
    "asin",
    "openlibrary",
    "openlibrary_work",
    "language",
];
const BOOK_NUMBERS: &[&str] = &[
    "pages",
    "sections",
    "sampled_pages",
    "characters",
    "lines",
    "text_bytes",
];
const BOOK_LISTS: &[&str] = &[
    "identifiers",
    "authors",
    "image_formats",
    "first_page_pixels",
    "largest_page_pixels",
    "first_page_points",
];

#[derive(Default)]
struct Rows(BTreeMap<(String, i32), String>);

impl Rows {
    fn add(&mut self, key: String, ordinal: i32, value: &Value) {
        let raw = match value {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            Value::Bool(value) => value.to_string(),
            _ => return,
        };
        if let Ok(key_type) = Key::lookup(Scope::File, &key)
            && key_type.parse(&raw).is_ok()
        {
            self.0.insert((key, ordinal), raw);
        }
    }

    fn fields(&mut self, prefix: &str, ordinal: i32, source: &Value, fields: &[&str]) {
        for field in fields {
            self.add(format!("{prefix}{field}"), ordinal, &source[*field]);
        }
    }

    fn list(&mut self, key: &str, source: &Value) {
        for (ordinal, value) in source.as_array().into_iter().flatten().enumerate() {
            self.add(key.to_owned(), ordinal as i32, value);
        }
    }

    async fn save(&self, conn: &mut PgConnection, id: Uuid) -> Result<()> {
        let mut rows = Vec::new();
        let mut streams = BTreeMap::new();
        for ((key, ordinal), value) in &self.0 {
            if let Some(field) = key.strip_prefix("probe_stream_")
                && let Some(column) = STREAM_COLUMNS.iter().position(|name| *name == field)
            {
                let stream = streams
                    .entry(*ordinal)
                    .or_insert([None; STREAM_COLUMNS.len()]);
                stream[column] = Some(value.as_str());
            } else {
                rows.push(((key, ordinal), value));
            }
        }
        let streams: Vec<_> = streams.into_iter().collect();
        for batch in streams.chunks(512) {
            let mut query =
                QueryBuilder::<Postgres>::new("INSERT INTO file_stream_facts (file_id,ordinal,");
            query.push(STREAM_COLUMNS.join(",")).push(") ");
            query.push_values(batch, |mut row, (ordinal, facts)| {
                row.push_bind(id).push_bind(ordinal);
                for value in facts {
                    row.push_bind(*value);
                }
            });
            query.build().execute(&mut *conn).await?;
        }
        for batch in rows.chunks(512) {
            let mut query = QueryBuilder::<Postgres>::new(
                "INSERT INTO file_details (file_id,key,ordinal,value) ",
            );
            query.push_values(batch.iter().copied(), |mut row, ((key, ordinal), value)| {
                row.push_bind(id)
                    .push_bind(key)
                    .push_bind(ordinal)
                    .push_bind(value);
            });
            query.push(" ON CONFLICT (file_id,key,ordinal) DO UPDATE SET value=excluded.value");
            query.build().execute(&mut *conn).await?;
        }
        Ok(())
    }
}

pub async fn save_hints(conn: &mut PgConnection, id: Uuid, hints: Option<&Hints>) -> Result<()> {
    sqlx::query("DELETE FROM file_details WHERE file_id=$1 AND starts_with(key,'nfo_')")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    if let Some(hints) = hints {
        let mut rows = Rows::default();
        let fields = serde_json::to_value(hints)?;
        rows.fields("nfo_", 0, &fields, NFO_FIELDS);
        rows.list("nfo_episode", &fields["episodes"]);
        rows.list("nfo_genre", &fields["genres"]);
        rows.list("nfo_edit", &fields["edits"]);
        if hints.ours {
            rows.add("nfo_ours".into(), 0, &fields["ours"]);
        }
        for name in NFO_IDS {
            rows.add(format!("nfo_{name}"), 0, &fields["ids"][*name]);
        }
        rows.save(conn, id).await?;
    }
    Ok(())
}

pub(super) async fn save_probe(
    conn: &mut PgConnection,
    id: Uuid,
    kind: Kind,
    probe: &Value,
) -> Result<()> {
    sqlx::query("DELETE FROM file_details WHERE file_id=$1 AND (starts_with(key,'probe_') OR starts_with(key,'book_'))")
        .bind(id).execute(&mut *conn).await?;
    sqlx::query("DELETE FROM file_stream_facts WHERE file_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    let mut rows = Rows::default();
    rows.add("probe_sample_decoded".into(), 0, &probe["sample_decoded"]);
    rows.add("probe_error".into(), 0, &probe["error"]);
    if kind == Kind::Books {
        rows.fields("book_", 0, probe, BOOK_TEXT);
        rows.fields("book_", 0, probe, BOOK_NUMBERS);
        rows.fields("book_", 0, probe, &["encrypted", "fixed_layout"]);
        for name in BOOK_LISTS {
            rows.list(&format!("book_{name}"), &probe[*name]);
        }
        for (ordinal, section) in probe["spine"].as_array().into_iter().flatten().enumerate() {
            rows.add("book_spine_href".into(), ordinal as i32, &section["href"]);
            rows.add("book_spine_chars".into(), ordinal as i32, &section["chars"]);
        }
    } else {
        rows.fields("book_", 0, &probe["book"], BOOK_AUDIO);
        let format = &probe["format"];
        for (field, key) in FORMAT_FIELDS {
            rows.add(format!("probe_format_{key}"), 0, &format[*field]);
        }
        save_tags(&mut rows, "probe_format_tag_", 0, &format["tags"]);
        for stream in probe["streams"].as_array().into_iter().flatten() {
            let Some(index) = stream["index"]
                .as_i64()
                .and_then(|v| i32::try_from(v).ok())
                .filter(|v| *v >= 0)
            else {
                continue;
            };
            rows.fields("probe_stream_", index, stream, STREAM_FIELDS);
            rows.add(
                "probe_stream_attached_pic".into(),
                index,
                &json!(stream["disposition"]["attached_pic"] == 1),
            );
            save_tags(&mut rows, "probe_stream_tag_", index, &stream["tags"]);
            for data in stream["side_data_list"].as_array().into_iter().flatten() {
                for name in ["rotation", "dv_profile", "dv_level"] {
                    rows.add(format!("probe_stream_{name}"), index, &data[name]);
                }
                if data["side_data_type"]
                    .as_str()
                    .is_some_and(|kind| kind.contains("SMPTE2094-40") || kind.contains("HDR10+"))
                {
                    rows.add("probe_stream_hdr10plus".into(), index, &json!(true));
                }
            }
        }
        if let Some(tags) = probe["music"]["tags"].as_object() {
            for (name, values) in tags {
                rows.list(&format!("probe_music_tag_{name}"), values);
            }
        }
        rows.list("probe_music_format", &probe["music"]["formats"]);
        rows.fields(
            "probe_music_",
            0,
            &probe["music"],
            &["has_lyrics", "truncated"],
        );
        for (ordinal, chapter) in probe["chapters"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            rows.add("probe_chapter_id".into(), ordinal as i32, &chapter["id"]);
        }
    }
    rows.save(conn, id).await
}

fn save_tags(rows: &mut Rows, prefix: &str, ordinal: i32, value: &Value) {
    let Some(tags) = value.as_object() else {
        return;
    };
    for (name, value) in tags {
        let name = name.to_ascii_lowercase();
        rows.add(format!("{prefix}{name}"), ordinal, value);
    }
}

pub(super) async fn load(
    conn: &mut PgConnection,
    ids: &[Uuid],
    facts: &mut HashMap<Uuid, FileFacts>,
) -> Result<()> {
    let rows = sqlx::query_as::<_, (Uuid, String, i32, String)>(
        "SELECT file_id,key,ordinal,value FROM file_details WHERE file_id=ANY($1)
            AND (starts_with(key,'probe_') OR starts_with(key,'book_') OR starts_with(key,'nfo_'))
         ORDER BY file_id,key,ordinal",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    for (id, key, ordinal, raw) in rows {
        let Some(facts) = facts.get_mut(&id) else {
            continue;
        };
        if let Ok(key_type) = Key::lookup(Scope::File, &key)
            && key_type.parse(&raw).is_ok()
        {
            restore(facts, &key, ordinal, raw);
        }
    }
    let streams =
        sqlx::query_as::<_, (Uuid, i32, Vec<Option<String>>)>(sqlx::AssertSqlSafe(format!(
            "SELECT file_id,ordinal,ARRAY[{}] FROM file_stream_facts
         WHERE file_id=ANY($1) ORDER BY file_id,ordinal",
            STREAM_COLUMNS.join(",")
        )))
        .bind(ids)
        .fetch_all(conn)
        .await?;
    for (id, ordinal, values) in streams {
        let Some(facts) = facts.get_mut(&id) else {
            continue;
        };
        for (field, value) in STREAM_COLUMNS.iter().zip(values) {
            if let Some(raw) = value {
                let key = format!("probe_stream_{field}");
                if let Ok(key_type) = Key::lookup(Scope::File, &key)
                    && key_type.parse(&raw).is_ok()
                {
                    restore(facts, &key, ordinal, raw);
                }
            }
        }
    }
    Ok(())
}

fn restore(facts: &mut FileFacts, key: &str, ordinal: i32, raw: String) {
    if let Some(field) = key.strip_prefix("nfo_") {
        let hints = facts.hints.get_or_insert_with(Hints::default);
        match field {
            "kind" => hints.kind = raw,
            "title" => hints.title = Some(raw),
            "original_title" => hints.original_title = Some(raw),
            "show_title" => hints.show_title = Some(raw),
            "artist" => hints.artist = Some(raw),
            "album_artist" => hints.album_artist = Some(raw),
            "year" => hints.year = raw.parse().ok(),
            "season" => hints.season = raw.parse().ok(),
            "episode" => hints.episodes.extend(raw.parse::<i32>().ok()),
            "plot" => hints.plot = Some(raw),
            "genre" => hints.genres.push(raw),
            "edit" => hints.edits.push(raw),
            "ours" => hints.ours = true,
            "rating_imdb" => hints.rating_imdb = Some(raw),
            id if NFO_IDS.contains(&id) => {
                hints.ids.insert(id.to_owned(), raw);
            }
            _ => (),
        }
    } else if let Some(field) = key.strip_prefix("book_") {
        let probe = if facts.document {
            &mut facts.probe
        } else {
            &mut facts.probe["book"]
        };
        if BOOK_LISTS.contains(&field) {
            let value = match field {
                "first_page_pixels" | "largest_page_pixels" => integer(&raw),
                "first_page_points" => raw.parse::<f64>().ok().map_or(Value::Null, |v| json!(v)),
                _ => json!(raw),
            };
            append(&mut probe[field], value);
        } else if let Some(field) = field.strip_prefix("spine_") {
            let value = if field == "chars" {
                integer(&raw)
            } else {
                json!(raw)
            };
            let spine = &mut probe["spine"];
            if !spine.is_array() {
                *spine = json!([]);
            }
            if let Some(items) = spine.as_array_mut() {
                items.resize_with(
                    items.len().max(ordinal as usize + 1),
                    || json!({"chars":null}),
                );
                items[ordinal as usize][field] = value;
            }
        } else if BOOK_NUMBERS.contains(&field)
            || (field == "version" && matches!(probe["format"].as_str(), Some("mobi" | "azw3")))
        {
            probe[field] = integer(&raw);
        } else if matches!(field, "encrypted" | "fixed_layout") {
            probe[field] = json!(raw == "true");
        } else {
            probe[field] = json!(raw);
        }
    } else if let Some(tag) = key.strip_prefix("probe_format_tag_") {
        facts.probe["format"]["tags"][tag] = json!(raw);
    } else if let Some(field) = key.strip_prefix("probe_format_") {
        let field = if field == "long_name" {
            "format_long_name"
        } else {
            field
        };
        facts.probe["format"][field] = json!(raw);
    } else if let Some(tag) = key.strip_prefix("probe_music_tag_") {
        append(&mut facts.probe["music"]["tags"][tag], json!(raw));
    } else if key == "probe_music_format" {
        append(&mut facts.probe["music"]["formats"], json!(raw));
    } else if let Some(field) = key.strip_prefix("probe_music_") {
        facts.probe["music"][field] = json!(raw == "true");
    } else if let Some(field) = key.strip_prefix("probe_stream_") {
        let Some(stream) = facts.probe["streams"].as_array_mut().and_then(|streams| {
            streams
                .binary_search_by_key(&i64::from(ordinal), |stream| {
                    stream["index"].as_i64().unwrap_or(-1)
                })
                .ok()
                .map(|pos| &mut streams[pos])
        }) else {
            return;
        };
        if let Some(tag) = field.strip_prefix("tag_") {
            stream["tags"][tag] = json!(raw);
        } else if field == "attached_pic" {
            stream["disposition"][field] = json!(u8::from(raw == "true"));
        } else if field == "hdr10plus" && raw == "true" {
            append(
                &mut stream["side_data_list"],
                json!({"side_data_type":"HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"}),
            );
        } else if field == "rotation" {
            append(
                &mut stream["side_data_list"],
                json!({"side_data_type":"Display Matrix","rotation":integer(&raw)}),
            );
        } else if matches!(field, "dv_profile" | "dv_level") {
            if !stream["side_data_list"].is_array() {
                stream["side_data_list"] = json!([]);
            }
            if let Some(list) = stream["side_data_list"].as_array_mut() {
                let i = list
                    .iter()
                    .position(|v| v["side_data_type"] == "DOVI configuration record")
                    .unwrap_or_else(|| {
                        list.push(json!({"side_data_type":"DOVI configuration record"}));
                        list.len() - 1
                    });
                list[i][field] = integer(&raw);
            }
        } else if matches!(field, "level" | "bits_per_sample") {
            stream[field] = integer(&raw);
        } else {
            stream[field] = json!(raw);
        }
    } else if key == "probe_chapter_id" {
        if let Ok(index) = facts.chapter_ordinals.binary_search(&ordinal) {
            facts.probe["chapters"][index]["id"] = integer(&raw);
        }
    } else if key == "probe_sample_decoded" {
        facts.probe["sample_decoded"] = json!(raw == "true");
    } else if key == "probe_error" {
        facts.probe["error"] = json!(raw);
    }
}

fn integer(raw: &str) -> Value {
    raw.parse::<i64>().ok().map_or(Value::Null, |v| json!(v))
}
