use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::keys::{Key, ParsedValue, Scope};

use super::{ApiError, invalid};

pub(super) const SCALARS: &[(&str, &str)] = &[
    ("accent", "accent"),
    ("ambient", "ambient"),
    ("ambientStrength", "ambient_strength"),
    ("bannerHeight", "banner_height"),
    ("bannerTrailer", "banner_trailer"),
    ("audioLanguage", "audio_language"),
    ("autoplay", "autoplay"),
    ("bass", "bass"),
    ("compactGrid", "compact_grid"),
    ("corners", "corners"),
    ("crossfade", "crossfade"),
    ("crossfeed", "crossfeed"),
    ("djMixing", "dj_mixing"),
    ("fit", "fit"),
    ("homeBanner", "home_banner"),
    ("flow", "flow"),
    ("leading", "leading"),
    ("loudnessMode", "loudness_mode"),
    ("loudnessTarget", "loudness_target"),
    ("lyricsRomaji", "lyrics_romaji"),
    ("lyricsTranslation", "lyrics_translation"),
    ("motion", "motion"),
    ("normalize", "normalize"),
    ("paperName", "paper_name"),
    ("preferredEdition", "preferred_edition"),
    ("radioStreams", "radio_streams"),
    ("reduceTransparency", "reduce_transparency"),
    ("skipIntros", "skip_intros"),
    ("skipPreviews", "skip_previews"),
    ("spread", "spread"),
    ("subtitleFormat", "subtitle_format"),
    ("subtitleSize", "subtitle_size"),
    ("subtitleStyle", "subtitle_style"),
    ("subtitles", "subtitles"),
    ("subtitlesForeignOnly", "subtitles_foreign_only"),
    ("surface", "surface"),
    ("textScale", "text_scale"),
    ("textSize", "text_size"),
    ("typeface", "typeface"),
];

fn scalar_key(wire: &str) -> Option<&'static str> {
    SCALARS
        .iter()
        .find_map(|&(name, stored)| (name == wire).then_some(stored))
}

fn slots(wire: &str) -> Vec<String> {
    match wire {
        "homeRows" => std::iter::once("home_rows".into())
            .chain((1..=32).flat_map(|i| [format!("home_row_{i}"), format!("home_row_{i}_shown")]))
            .collect(),
        "equalizer" => ["eq_on".to_owned(), "eq_preset".to_owned()]
            .into_iter()
            .chain((1..=10).map(|i| format!("eq_band_{i}")))
            .collect(),
        _ => scalar_key(wire).into_iter().map(str::to_owned).collect(),
    }
}

fn scalar(raw: &Value) -> Result<String, ApiError> {
    match raw {
        Value::Bool(v) => Ok(v.to_string()),
        Value::Number(v) => Ok(v.to_string()),
        Value::String(v) => Ok(v.clone()),
        _ => Err(invalid()),
    }
}

fn encode(wire: &str, value: &Value) -> Result<Vec<(String, String)>, ApiError> {
    let mut rows = Vec::new();
    match wire {
        "homeRows" => {
            let home = value.as_array().ok_or_else(invalid)?;
            rows.push(("home_rows".into(), home.len().to_string()));
            for (i, row) in (1..).zip(home) {
                rows.push((format!("home_row_{i}"), scalar(&row["id"])?));
                rows.push((format!("home_row_{i}_shown"), scalar(&row["shown"])?));
            }
        }
        "equalizer" => {
            rows.push(("eq_on".into(), scalar(&value["on"])?));
            rows.push(("eq_preset".into(), scalar(&value["preset"])?));
            for (i, gain) in (1..).zip(value["gains"].as_array().ok_or_else(invalid)?) {
                rows.push((format!("eq_band_{i}"), scalar(gain)?));
            }
        }
        _ => {
            let key = scalar_key(wire).ok_or_else(invalid)?;
            rows.push((key.into(), scalar(value)?));
        }
    }
    for (name, value) in &rows {
        Key::lookup(Scope::Account, name)
            .and_then(|key| key.parse(value))
            .map_err(|_| invalid())?;
    }
    Ok(rows)
}

fn decode(key: &str, stored: &BTreeMap<String, String>) -> Option<Value> {
    let value = Key::lookup(Scope::Account, key)
        .ok()?
        .parse(stored.get(key)?)
        .ok()?;
    Some(match value.parsed() {
        ParsedValue::Bool(v) => json!(v),
        ParsedValue::Number(v) => json!(v),
        ParsedValue::Integer(v) => json!(v),
        ParsedValue::Unsigned(v) => json!(v),
        ParsedValue::SubtitleSize(v) => json!(format!("{v:?}")),
        _ => json!(value.public_text()?),
    })
}

pub(super) async fn load(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<BTreeMap<String, Value>, ApiError> {
    let stored: BTreeMap<_, _> = sqlx::query_as::<_, (String, String)>(
        "SELECT key, value FROM config WHERE account_id = $1",
    )
    .bind(user)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    let mut entries: BTreeMap<_, _> = SCALARS
        .iter()
        .filter_map(|&(wire, key)| Some((wire.to_owned(), decode(key, &stored)?)))
        .collect();
    if let Some(count) = decode("home_rows", &stored).and_then(|v| v.as_u64()) {
        let rows: Option<Vec<_>> = (1..=count)
            .map(|i| {
                Some(json!({
                    "id": decode(&format!("home_row_{i}"), &stored)?,
                    "shown": decode(&format!("home_row_{i}_shown"), &stored)?,
                }))
            })
            .collect();
        if let Some(rows) = rows {
            entries.insert("homeRows".into(), json!(rows));
        }
    }
    if let (Some(on), Some(preset), Some(gains)) = (
        decode("eq_on", &stored),
        decode("eq_preset", &stored),
        (1..=10)
            .map(|i| decode(&format!("eq_band_{i}"), &stored))
            .collect::<Option<Vec<_>>>(),
    ) {
        entries.insert(
            "equalizer".into(),
            json!({"on": on, "preset": preset, "gains": gains}),
        );
    }
    Ok(entries)
}

pub(super) async fn change(
    conn: &mut PgConnection,
    user: Uuid,
    wire: &str,
    value: Option<&Value>,
) -> Result<bool, ApiError> {
    let (keys, values): (Vec<_>, Vec<_>) = value
        .map(|v| encode(wire, v))
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .unzip();
    let obsolete: Vec<_> = slots(wire)
        .into_iter()
        .filter(|key| !keys.contains(key))
        .collect();
    let removed = sqlx::query("DELETE FROM config WHERE account_id = $1 AND key = ANY($2)")
        .bind(user)
        .bind(obsolete)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    let written = sqlx::query(
        "INSERT INTO config (account_id, key, value)
         SELECT $1, key, value FROM unnest($2::text[], $3::text[]) AS input(key,value)
         ON CONFLICT (account_id, key) DO UPDATE SET value = excluded.value, updated_at = clock_timestamp()
         WHERE config.value IS DISTINCT FROM excluded.value",
    ).bind(user).bind(keys).bind(values).execute(conn).await?.rows_affected();
    Ok(removed + written > 0)
}

#[cfg(test)]
mod subtitle_tests;
