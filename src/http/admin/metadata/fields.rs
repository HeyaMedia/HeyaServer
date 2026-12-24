//! Compare one saved edition with the scanner and this server's field locks.
use super::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Serialize, JsonSchema)]
pub(super) struct ReviewFields {
    version: String,
    title: Option<String>,
    title_source: Option<String>,
    date: Option<String>,
    date_source: Option<String>,
    overview: Option<String>,
    overview_source: Option<String>,
    local_year: Option<String>,
    local_overview: Option<String>,
    artwork: Vec<ReviewArtwork>,
    pinned: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ReviewArtwork {
    pub(super) id: String,
    pub(super) slot: String,
    /// The provider of the picture.
    source: String,
    language: Option<String>,
    width: Option<u64>,
    height: Option<u64>,
    pub(super) preview: String,
    selected: bool,
}

const SLOTS: [&str; 4] = ["poster", "backdrop", "still", "logo"];

pub(super) fn artwork(record: &Value, edits: &BTreeMap<String, String>) -> Vec<ReviewArtwork> {
    let mut seen = BTreeSet::new();
    let mut images = Vec::new();
    for image in record["artwork"].as_array().into_iter().flatten() {
        let Some(id) = image["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let single = Value::Array(vec![image.clone()]);
        let Some((slot, preview)) = SLOTS.into_iter().find_map(|slot| {
            crate::http::choose_artwork(&single, slot).map(|preview| (slot, preview))
        }) else {
            continue;
        };
        if !seen.insert((slot, preview.clone())) {
            continue;
        }
        images.push(ReviewArtwork {
            id: id.into(),
            slot: slot.into(),
            source: image["source"].as_str().unwrap_or("catalog").into(),
            language: image["language"].as_str().map(str::to_owned),
            width: image["width"].as_u64(),
            height: image["height"].as_u64(),
            selected: edits.get(&format!("artwork_{slot}")) == Some(&preview),
            preview,
        });
    }
    images
}

/// Name each listed picture by its address of this server. A choice is sent
/// back as its `id`.
pub(super) fn addressed(mut images: Vec<ReviewArtwork>) -> Vec<ReviewArtwork> {
    images.retain_mut(|image| {
        let url = crate::http::slot_address(&image.slot, &image.preview);
        url.map(|url| image.preview = url).is_some()
    });
    images
}

pub(super) async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ReviewFields>> {
    let sql = format!(
        "{CATALOG}{REVIEW_ONE}{REVIEW_QUEUE}
         SELECT version,document_key,
                ARRAY(SELECT key FROM entity_overrides WHERE entity_id=q.id ORDER BY key),
                ARRAY(SELECT value FROM entity_overrides WHERE entity_id=q.id ORDER BY key)
         FROM review_queue q"
    );
    let (version, key, names, values): (String, Option<String>, Vec<String>, Vec<String>) =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(None::<Uuid>)
            .bind(id)
            .fetch_one(&pool)
            .await?;
    let edits: BTreeMap<_, _> = names.into_iter().zip(values).collect();
    let doc = match key {
        Some(key) => crate::metadata::document(&key)
            .await
            .map_err(ApiError::unavailable)?,
        None => Value::Null,
    };
    let record = &doc["record"];
    let source = |key: &str| {
        record["evidence"][key]["source"]
            .as_str()
            .map(str::to_owned)
    };
    Ok(Json(ReviewFields {
        version,
        title: record["title"].as_str().map(str::to_owned),
        title_source: source("title"),
        date: record["date"].as_str().map(str::to_owned),
        date_source: source("date"),
        overview: record["overview"].as_str().map(str::to_owned),
        overview_source: source("overview"),
        local_year: edits.get("year").cloned(),
        local_overview: edits.get("overview").cloned(),
        artwork: addressed(artwork(record, &edits)),
        pinned: edits
            .keys()
            .filter_map(|k| k.strip_prefix("artwork_").map(str::to_owned))
            .collect(),
    }))
}

pub(super) async fn edit(conn: &mut PgConnection, id: Uuid, input: &ReviewDecision) -> Result<()> {
    use ReviewAction::*;
    let field = || {
        input
            .value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)
    };
    let (key, value) = match input.action {
        EditYear => {
            let year = field()?
                .parse::<u16>()
                .ok()
                .filter(|n| (1..=9999).contains(n))
                .ok_or_else(invalid)?;
            ("year".into(), Some(year.to_string()))
        }
        ResetYear => ("year".into(), None),
        EditOverview => {
            let text = field()?;
            if text.len() > 16_384 || text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
                return Err(invalid());
            }
            ("overview".into(), Some(text.to_owned()))
        }
        ResetOverview => ("overview".into(), None),
        PinArtwork => {
            // Never accept a URL from a client. Resolve the ID against the locked
            // document with exactly the same host and role checks used for browse.
            let key: Option<String> =
                sqlx::query_scalar("SELECT document_key FROM entity_metadata WHERE entity_id=$1")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            let doc = crate::metadata::document(&key.ok_or_else(invalid)?)
                .await
                .map_err(ApiError::unavailable)?;
            let wanted = field()?;
            let image = artwork(&doc["record"], &BTreeMap::new())
                .into_iter()
                .find(|image| image.id == wanted)
                .ok_or_else(invalid)?;
            (format!("artwork_{}", image.slot), Some(image.preview))
        }
        ResetArtwork => {
            let slot = field()?;
            if !SLOTS.contains(&slot) {
                return Err(invalid());
            }
            (format!("artwork_{slot}"), None)
        }
        _ => return Err(invalid()),
    };
    if key == "year" {
        crate::metadata::set_edit(conn, id, "year", value.as_deref())
            .await
            .map_err(ApiError::unavailable)?;
    } else if let Some(value) = value {
        sqlx::query(
            "INSERT INTO entity_overrides(entity_id,key,value) VALUES($1,$2,$3)
                     ON CONFLICT(entity_id,key) DO UPDATE SET value=excluded.value",
        )
        .bind(id)
        .bind(key)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query("DELETE FROM entity_overrides WHERE entity_id=$1 AND key=$2")
            .bind(id)
            .bind(key)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query("UPDATE entities SET changed_at=now() WHERE id=$1")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}
