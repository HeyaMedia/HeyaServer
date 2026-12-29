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
    /// The provider of the picture, or `file` for one in the item's own folder.
    pub(super) source: String,
    /// The name of the file, for one in the item's own folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    pub(super) language: Option<String>,
    width: Option<u64>,
    height: Option<u64>,
    pub(super) preview: String,
    pub(super) selected: bool,
    /// How many people voted for it, where the provider counts that.
    pub(super) votes: Option<u64>,
    /// Their average out of ten. Fanart.tv counts upvotes and has none.
    pub(super) score: Option<f64>,
    /// The picture that the item shows now.
    pub(super) in_use: bool,
    /// The place among several chosen backdrops, the main one is 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) position: Option<usize>,
}

impl ReviewArtwork {
    /// What a choice of it keeps, before it is addressed.
    pub(super) fn value(&self) -> &str {
        if self.source == "file" {
            &self.id
        } else {
            &self.preview
        }
    }

    /// The place in a list, smallest first. Fanart.tv counts upvotes. A score
    /// out of ten is weighed with its count, so that ten votes of 6 stand like
    /// six upvotes and one vote of 10 does not beat them.
    pub(super) fn rank(&self, language: &str) -> impl Ord + use<> {
        let votes = self.votes.unwrap_or(0) as f64;
        let weight = self.score.map_or(votes, |score| votes * score / 10.0);
        let foreign = self.language.as_deref().is_some_and(|own| own != language);
        let pixels = self.width.unwrap_or(0) * self.height.unwrap_or(0);
        (
            !self.in_use,
            self.position.unwrap_or(usize::MAX),
            self.source != "file",
            std::cmp::Reverse((weight * 100.0) as u64),
            foreign,
            std::cmp::Reverse(pixels),
            self.id.clone(),
        )
    }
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
        let known = crate::http::further(record, image).or_else(|| {
            SLOTS.into_iter().find_map(|slot| {
                crate::http::choose_artwork(&single, slot).map(|preview| (slot, preview))
            })
        });
        let Some((slot, preview)) = known else {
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
            votes: image["votes"].as_u64().or_else(|| image["likes"].as_u64()),
            score: image["score"].as_f64(),
            in_use: false,
            position: None,
            file: None,
            preview,
        });
    }
    images
}

/// A picture file in the item's own folder, as a choice.
pub(super) fn of_file(
    slot: &str,
    file: crate::http::client::BesideFile,
    chosen: bool,
) -> ReviewArtwork {
    ReviewArtwork {
        id: file.value,
        slot: slot.into(),
        source: "file".into(),
        file: Some(file.name),
        language: None,
        width: None,
        height: None,
        preview: file.url,
        selected: chosen,
        votes: None,
        score: None,
        in_use: false,
        position: None,
    }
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
        "{CATALOG}{REVIEW_ONE}{ISSUES}{REVIEW_QUEUE}
         SELECT version,document_key,
                ARRAY(SELECT key FROM entity_fields WHERE field_type='edit' AND entity_id=q.id ORDER BY key),
                ARRAY(SELECT value FROM entity_fields WHERE field_type='edit' AND entity_id=q.id ORDER BY key)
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
            "INSERT INTO entity_fields(field_type,entity_id,key,value) VALUES('edit',$1,$2,$3)
                     ON CONFLICT(entity_id,key) WHERE field_type='edit' DO UPDATE SET value=excluded.value",
        )
        .bind(id)
        .bind(key)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query(
            "DELETE FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key=$2",
        )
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_artist_has_kinds_of_picture_that_a_film_has_not() {
        let picture = |kind: &str| {
            json!({"id":kind,"source":"audiodb","category":kind,
            "path":format!("https://r2.theaudiodb.com/images/{kind}.png")})
        };
        let all = [
            "cutout",
            "clearart",
            "banner",
            "wide",
            "artistbackground",
            "musiclogo",
        ];
        let mut record = json!({"detail":{"kind":"artist"},
            "artwork":all.map(picture).to_vec()});
        let slots = |record: &Value| -> Vec<String> {
            let listed = artwork(record, &BTreeMap::new()).into_iter();
            listed.map(|picture| picture.slot).collect()
        };
        assert_eq!(
            slots(&record),
            ["cutout", "clearart", "banner", "wide", "backdrop", "logo"]
        );
        record["detail"]["kind"] = json!("movie");
        assert!(
            !slots(&record)
                .iter()
                .any(|slot| slot == "cutout" || slot == "wide")
        );
    }

    #[test]
    fn artwork_order_puts_the_picture_in_use_first_and_then_the_votes() {
        let picture = |id: &str, extra: serde_json::Value| {
            let mut image = json!({"id":id,"source":"tmdb","category":"poster",
                "path":format!("/{id}.jpg"),"language":"en","width":1000,"height":1500});
            image
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            image
        };
        let record = json!({"artwork":[
            picture("unvoted", json!({})),
            picture("one-ten", json!({"votes":1,"score":10.0})),
            picture("ten-sixes", json!({"votes":10,"score":6.0})),
            picture("upvoted", json!({"source":"fanart","likes":4,
                "path":"https://assets.fanart.tv/fanart/a.jpg"})),
            picture("foreign", json!({"language":"de"})),
            picture("used", json!({})),
        ]});
        let mut found = artwork(&record, &BTreeMap::new());
        for picture in &mut found {
            picture.in_use = picture.id == "used";
        }
        found.sort_by_cached_key(|picture| picture.rank("en"));
        let order: Vec<_> = found.iter().map(|picture| picture.id.as_str()).collect();
        assert_eq!(
            order,
            [
                "used",
                "ten-sixes",
                "upvoted",
                "one-ten",
                "unvoted",
                "foreign"
            ]
        );
    }
}
