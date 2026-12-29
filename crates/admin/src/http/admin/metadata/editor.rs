//! Correct one item by hand. An edit wins over every scan and refresh.
use super::*;
use crate::http::client::{beside, preview_url, prune_uploads, save_upload};
use crate::metadata::{EDIT_ORDINAL, apply_edits, record, record_date, set_edit};
use aide::axum::routing::{delete_with, patch_with};
use axum::{body::Bytes, extract::DefaultBodyLimit};
use chrono::NaiveDate;
use std::collections::BTreeMap;

const MAX_UPLOAD: usize = 15 * 1024 * 1024;

pub(super) fn routes() -> ApiRouter<PgPool> {
    let uploads = ApiRouter::new()
        .api_route(
            "/v1/admin/metadata/{id}/artwork/{slot}/upload",
            post_with(upload, |op| {
                admin(op, "adminUploadArtwork")
                    .summary("Upload a JPEG, PNG or WebP picture for one artwork slot")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .layer(DefaultBodyLimit::max(MAX_UPLOAD));
    ApiRouter::new()
        .api_route(
            "/v1/admin/metadata/{id}/fields",
            get_with(read_fields, |op| {
                admin(op, "adminItemFields")
                    .summary("Read each editable field, its source and whether it is edited")
                    .response::<200, Json<ItemFields>>()
                    .response::<404, Json<Problem>>()
            })
            .merge(patch_with(write_fields, |op| {
                admin(op, "adminEditItemFields")
                    .summary("Save hand edits, or reset fields with null")
                    .response::<200, Json<ItemFields>>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
                    .response::<409, Json<Problem>>()
            })),
        )
        .api_route(
            "/v1/admin/metadata/{id}/artwork",
            get_with(read_artwork, |op| {
                admin(op, "adminItemArtwork")
                    .summary("List the known pictures of an item and the current choices")
                    .response::<200, Json<ItemArtwork>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/artwork/{slot}",
            put_with(choose, |op| {
                admin(op, "adminChooseArtwork")
                    .summary("Use one listed picture for an artwork slot")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            })
            .merge(delete_with(remove, |op| {
                admin(op, "adminRemoveArtwork")
                    .summary("Remove the chosen or uploaded picture of a slot")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            })),
        )
        .merge(uploads)
}

fn names(kind: &str) -> &'static [&'static str] {
    match kind {
        "movie" | "series" => &[
            "title",
            "sort_title",
            "original_title",
            "original_language",
            "year",
            "release_date",
            "overview",
            "tagline",
            "content_rating",
            "genres",
            "keywords",
        ],
        "season" => &["title", "sort_title", "year", "release_date", "overview"],
        "episode" => &[
            "title",
            "sort_title",
            "original_title",
            "release_date",
            "overview",
            "content_rating",
        ],
        "artist" => &["title", "sort_title", "overview", "genres"],
        "album" => &[
            "title",
            "sort_title",
            "year",
            "release_date",
            "overview",
            "genres",
            "album_type",
            "label",
        ],
        "track" => &["title", "sort_title", "genres"],
        _ => &[],
    }
}

fn slots(kind: &str) -> &'static [&'static str] {
    match kind {
        "movie" | "series" => &["poster", "backdrop", "logo", "clearart", "banner"],
        "artist" => &[
            "poster", "backdrop", "logo", "cutout", "clearart", "banner", "wide",
        ],
        "season" | "album" | "track" => &["poster"],
        "episode" => &["still"],
        _ => &[],
    }
}

/// The key for details and edits in `entity_fields`.
fn stored(name: &str) -> &str {
    match name {
        "genres" => "genre",
        "keywords" => "keyword",
        "original_language" => "language",
        "album_type" => "release_type",
        other => other,
    }
}

#[derive(Serialize, JsonSchema)]
struct ItemFields {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    /// Changes whenever the item changes.
    revision: crate::Timestamp,
    fields: Vec<Field>,
}

#[derive(Serialize, JsonSchema)]
struct Field {
    name: &'static str,
    /// Text, a year number, a list of genres or null.
    value: Value,
    edited: bool,
    /// edit, provider, nfo, file or none.
    source: &'static str,
    /// The metadata provider, when the record names it.
    provider: Option<String>,
    /// The value that a reset returns. It equals `value` without an edit.
    reset_value: Value,
}

#[derive(sqlx::FromRow)]
struct ItemRow {
    library_id: Uuid,
    kind: String,
    title: String,
    display_title: String,
    sort_title: String,
    default_sort: String,
    year: Option<i32>,
    release_date: Option<NaiveDate>,
    release_type: Option<String>,
    revision: crate::Timestamp,
}

/// Lock an available item and return its kind.
async fn lock(conn: &mut PgConnection, id: Uuid) -> Result<String> {
    sqlx::query_scalar(
        "SELECT e.kind FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         WHERE e.id=$1 AND e.available FOR UPDATE OF e",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(hidden)
}

async fn read_fields(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ItemFields>> {
    editor.item(&pool, id).await?;
    Ok(Json(load(&pool, id).await?))
}

fn source(ordinal: i32) -> &'static str {
    if ordinal >= crate::metadata::PROVIDER_ORDINAL {
        "provider"
    } else if ordinal >= crate::metadata::NFO_ORDINAL {
        "nfo"
    } else {
        "file"
    }
}

async fn load(pool: &PgPool, id: Uuid) -> Result<ItemFields> {
    let mut conn = pool.acquire().await?;
    let item: ItemRow = sqlx::query_as(
        "SELECT e.library_id,e.kind,e.title,e.display_title,e.sort_title,
                heya_search_fold(e.display_title) AS default_sort,e.year,e.release_date,
                a.release_type,e.changed_at AS revision
         FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         LEFT JOIN entity_specs a ON a.kind='album' AND a.id=e.id WHERE e.id=$1 AND e.available",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(hidden)?;
    let edits: BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT key,value FROM entity_fields WHERE field_type='edit' AND entity_id=$1",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    // An edited year is in the item itself. The edit holds the one before it.
    let year =
        match edits.contains_key("year") {
            true => sqlx::query_scalar(
                "SELECT original::integer FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='year'",
            )
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
            false => item.year,
        };
    let rows: Vec<(String, i32, String)> = sqlx::query_as(
        "SELECT key,ordinal,value FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND ordinal<$2
         ORDER BY ordinal",
    )
    .bind(id)
    .bind(EDIT_ORDINAL)
    .fetch_all(&mut *conn)
    .await?;
    let record = record(&mut conn, id).await.map_err(ApiError::unavailable)?;
    let fields = names(&item.kind)
        .iter()
        .map(|&name| {
            let key = stored(name);
            let edit = edits.get(key);
            let shadow = format!("{key}_source");
            let lookup = if edit.is_some() { shadow.as_str() } else { key };
            let mut matching = rows.iter().filter(|row| row.0 == lookup).peekable();
            let detail_source = matching.peek().map(|row| source(row.1));
            let detail = matching.next().map(|row| row.2.clone());
            let (fallback, mut from): (Value, &'static str) = match name {
                "title" => {
                    let provider = record["title"].as_str();
                    let fallback = match (edit, provider) {
                        (None, _) => item.display_title.as_str(),
                        (Some(_), Some(title)) => title,
                        (Some(_), None) => item.title.as_str(),
                    };
                    let from = if provider == Some(fallback) {
                        "provider"
                    } else {
                        "file"
                    };
                    (fallback.into(), from)
                }
                "sort_title" => {
                    let fallback = if edit.is_some() {
                        &item.default_sort
                    } else {
                        &item.sort_title
                    };
                    (fallback.as_str().into(), "file")
                }
                "year" => {
                    let from = match (year, record_date(&record)) {
                        (None, _) => "none",
                        (Some(year), Some(date)) if chrono::Datelike::year(&date) == year => {
                            "provider"
                        }
                        _ => "file",
                    };
                    (year.into(), from)
                }
                "release_date" => {
                    let date = if edit.is_some() {
                        record_date(&record)
                    } else {
                        item.release_date
                    };
                    (date.map(|date| date.to_string()).into(), "provider")
                }
                "album_type" => {
                    let kind = if edit.is_some() {
                        record["detail"]["data"]["primary_type"]
                            .as_str()
                            .map(str::to_owned)
                    } else {
                        item.release_type.clone()
                    };
                    (kind.into(), "provider")
                }
                "genres" | "keywords" => {
                    let mut genres: Vec<&str> = Vec::new();
                    for row in rows.iter().filter(|row| row.0 == lookup) {
                        if !genres.contains(&row.2.as_str()) {
                            genres.push(&row.2);
                        }
                    }
                    (genres.into(), detail_source.unwrap_or("none"))
                }
                "overview" => match detail {
                    Some(text) => (text.into(), detail_source.unwrap_or("none")),
                    None => (record["overview"].clone(), "provider"),
                },
                _ => (detail.into(), detail_source.unwrap_or("none")),
            };
            if fallback.is_null() || fallback.as_array().is_some_and(Vec::is_empty) {
                from = "none";
            }
            let value = match edit {
                None => fallback.clone(),
                Some(text) if matches!(name, "genres" | "keywords") => {
                    serde_json::from_str(text).unwrap_or_default()
                }
                Some(text) if name == "year" => text.parse::<i32>().ok().into(),
                Some(text) => text.as_str().into(),
            };
            let evidence = match name {
                "release_date" | "year" => "date",
                "genres" => "genres",
                other => other,
            };
            Field {
                name,
                value,
                edited: edit.is_some(),
                source: if edit.is_some() { "edit" } else { from },
                provider: (edit.is_none() && from == "provider")
                    .then(|| record["evidence"][evidence]["source"].as_str())
                    .flatten()
                    .map(str::to_owned),
                reset_value: fallback,
            }
        })
        .collect();
    Ok(ItemFields {
        id,
        library_id: item.library_id,
        kind: item.kind,
        revision: item.revision,
        fields,
    })
}

/// Check one new value and return the text to store.
fn parse(name: &str, value: &Value) -> Option<String> {
    let text = |limit: usize| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| {
                !text.is_empty()
                    && text.len() <= limit
                    && !text.chars().any(|c| c.is_control() && !c.is_whitespace())
            })
            .map(str::to_owned)
    };
    match name {
        "title" => text(1024),
        "sort_title" => text(512).filter(|text| text.chars().count() <= 256),
        "original_title" | "label" => text(1024),
        "tagline" => text(2048),
        "content_rating" => text(64),
        "overview" => text(16_384),
        "original_language" => text(16).filter(|code| {
            code.len() >= 2 && code.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-')
        }),
        "year" => value
            .as_i64()
            .filter(|year| (1..=9999).contains(year))
            .map(|year| year.to_string()),
        "release_date" => text(10)
            .filter(|date| date.len() == 10 && NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()),
        "album_type" => {
            let wanted = text(16)?;
            ["Album", "Single", "EP", "Broadcast", "Other"]
                .into_iter()
                .find(|kind| kind.eq_ignore_ascii_case(&wanted))
                .map(str::to_owned)
        }
        "genres" | "keywords" => {
            let limit = if name == "genres" { 50 } else { 200 };
            let mut genres: Vec<&str> = Vec::new();
            for genre in value.as_array()? {
                let genre = genre.as_str()?.trim();
                if genre.is_empty() || genre.len() > 200 || genre.chars().any(char::is_control) {
                    return None;
                }
                if !genres
                    .iter()
                    .any(|seen| seen.to_lowercase() == genre.to_lowercase())
                {
                    genres.push(genre);
                }
            }
            (genres.len() <= limit)
                .then(|| serde_json::to_string(&genres).ok())
                .flatten()
        }
        _ => None,
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FieldEdits {
    /// Field names and new values. Null resets a field.
    fields: BTreeMap<String, Value>,
    /// The `revision` that was read. The edit is refused when the item has
    /// changed since, so that a refresh is not written over.
    revision: Option<crate::Timestamp>,
}

async fn write_fields(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<FieldEdits>,
) -> Result<Json<ItemFields>> {
    let actor = editor.item(&pool, id).await?;
    let mut tx = pool.begin().await?;
    let kind = lock(&mut tx, id).await?;
    if let Some(revision) = input.revision {
        let same: bool = sqlx::query_scalar("SELECT changed_at=$2 FROM entities WHERE id=$1")
            .bind(id)
            .bind(revision)
            .fetch_one(&mut *tx)
            .await?;
        if !same {
            return Err(conflict("item_changed"));
        }
    }
    let allowed = names(&kind);
    let mut changes = Vec::new();
    for (name, value) in &input.fields {
        if !allowed.contains(&name.as_str()) {
            return Err(invalid());
        }
        let value = match value {
            Value::Null => None,
            value => Some(parse(name, value).ok_or_else(invalid)?),
        };
        changes.push((name.as_str(), value));
    }
    if changes.is_empty() {
        return Err(invalid());
    }
    for (name, value) in changes {
        if name == "title" {
            set_title(&mut tx, id, value.as_deref())
                .await
                .map_err(|_| invalid())?;
        } else {
            set_edit(&mut tx, id, stored(name), value.as_deref())
                .await
                .map_err(ApiError::unavailable)?;
        }
    }
    apply_edits(&mut tx, &[id]).await?;
    sqlx::query("UPDATE entities SET changed_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    crate::db::audit(&mut tx, Some(actor), "metadata.fields_edited", id).await?;
    tx.commit().await?;
    Ok(Json(load(&pool, id).await?))
}

#[derive(Serialize, JsonSchema)]
struct ItemArtwork {
    slots: Vec<ArtworkSlot>,
    /// The pictures that the saved metadata record lists for these slots, per
    /// slot: the one in use, then by votes, then those in the item's language
    /// or without text, then by size.
    pictures: Vec<fields::ReviewArtwork>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ArtworkQuery")]
struct ArtworkQuery {
    /// Read one slot only.
    slot: Option<String>,
    /// A language code, or `none` for pictures without text.
    language: Option<String>,
    /// The most pictures of each slot. All without it.
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
}

#[derive(Serialize, JsonSchema)]
struct ArtworkLanguage {
    /// Null for pictures without text.
    language: Option<String>,
    count: usize,
}

#[derive(Serialize, JsonSchema)]
struct ArtworkSlot {
    slot: &'static str,
    /// upload, chosen or automatic.
    state: &'static str,
    /// The picture that this server shows. It can return 404 when there is none.
    url: String,
    /// The pictures of this slot in the asked language.
    total: usize,
    /// The pictures of this slot in each language.
    languages: Vec<ArtworkLanguage>,
    /// The backdrops that somebody chose to change softly, in their order: the
    /// `id` of each, or `upload` for the uploaded one.
    #[serde(skip_serializing_if = "Option::is_none")]
    chosen: Option<Vec<String>>,
}

async fn kind_of(pool: &PgPool, id: Uuid) -> Result<String> {
    sqlx::query_scalar(
        "SELECT e.kind FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         WHERE e.id=$1 AND e.available",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)
}

async fn read_artwork(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ArtworkQuery>,
) -> Result<Json<ItemArtwork>> {
    let actor = editor.item(&pool, id).await?;
    let kind = kind_of(&pool, id).await?;
    let edits: BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT key,value FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key LIKE 'artwork_%'",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    let mut conn = pool.acquire().await?;
    let record = record(&mut conn, id).await.map_err(ApiError::unavailable)?;
    let slots = slots(&kind);
    let mut current: Vec<_> = slots
        .iter()
        .filter(|&&slot| query.slot.as_deref().is_none_or(|wanted| wanted == slot))
        .map(|&slot| {
            let role = match (slot, kind.as_str()) {
                ("poster", "album" | "track") => "cover",
                ("poster", "artist") => "portrait",
                _ => slot,
            };
            let chosen = edits.get(&format!("artwork_{slot}"));
            ArtworkSlot {
                slot,
                state: match chosen {
                    Some(value) if value.starts_with("upload:") => "upload",
                    Some(_) => "chosen",
                    None => "automatic",
                },
                url: match chosen {
                    Some(value) => preview_url(id, role, 480, value),
                    None => format!("/v1/items/{id}/artwork/{role}?w=480"),
                },
                total: 0,
                languages: Vec::new(),
                chosen: None,
            }
        })
        .collect();
    let mut all = fields::artwork(&record, &edits);
    let several = several(&edits);
    for slot in &mut current {
        let chosen = edits.get(&format!("artwork_{}", slot.slot));
        let files = beside(&pool, actor, id, slot.slot).await?;
        let first = files.first().map(|file| file.value.clone());
        for file in files {
            let own = chosen == Some(&file.value);
            all.push(fields::of_file(slot.slot, file, own));
        }
        let listed = (slot.state == "automatic")
            .then(|| {
                crate::http::automatic(&record, slot.slot)
                    .or_else(|| crate::http::choose_artwork(&record["artwork"], slot.slot))
            })
            .flatten();
        // Movies and series show the files of their folder before others.
        // The further kinds do so for everything.
        let files_first = matches!(kind.as_str(), "movie" | "series" | "season" | "episode")
            || crate::http::FURTHER.contains(&slot.slot);
        let shown = match (listed, first) {
            _ if slot.state != "automatic" => None,
            (Some(_), Some(file)) if files_first => Some(file),
            (Some(url), _) => Some(url),
            (None, file) => file,
        };
        if slot.slot == "backdrop" && !several.is_empty() {
            let id = |value: &String| {
                if value.starts_with("upload:") {
                    return Some("upload".to_owned());
                }
                let mut listed = all.iter().filter(|picture| picture.slot == slot.slot);
                listed
                    .find(|picture| picture.value() == value)
                    .map(|picture| picture.id.clone())
            };
            slot.chosen = Some(order(chosen, &several).filter_map(id).collect());
        }
        for picture in all.iter_mut().filter(|picture| picture.slot == slot.slot) {
            let value = picture.value().to_owned();
            picture.in_use = picture.selected || shown.as_ref() == Some(&value);
            if slot.slot == "backdrop" && !several.is_empty() {
                picture.position = order(chosen, &several).position(|one| *one == value);
                picture.selected = picture.position.is_some();
                picture.in_use = picture.selected;
            }
        }
    }
    let all = fields::addressed(all);
    let own = record["language"].as_str().unwrap_or("en");
    let own = own.split('-').next().unwrap_or(own).to_owned();
    let mut by_slot: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for picture in all {
        by_slot
            .entry(picture.slot.clone())
            .or_default()
            .push(picture);
    }
    let mut pictures = Vec::new();
    for slot in &mut current {
        let mut found = by_slot.remove(slot.slot).unwrap_or_default();
        if slot.state == "automatic"
            && crate::http::FURTHER.contains(&slot.slot)
            && let Some(shown) = found.iter().find(|picture| picture.in_use)
        {
            slot.url = shown.preview.clone();
        }
        let mut languages = BTreeMap::new();
        for picture in &found {
            *languages.entry(picture.language.clone()).or_insert(0) += 1;
        }
        slot.languages = languages
            .into_iter()
            .map(|(language, count)| ArtworkLanguage { language, count })
            .collect();
        if let Some(wanted) = query.language.as_deref() {
            found.retain(|picture| picture.language.as_deref().unwrap_or("none") == wanted);
        }
        slot.total = found.len();
        found.sort_by_cached_key(|picture| picture.rank(&own));
        pictures.extend(
            found
                .into_iter()
                .skip(query.offset)
                .take(query.limit.unwrap_or(usize::MAX)),
        );
    }
    Ok(Json(ItemArtwork {
        slots: current,
        pictures,
    }))
}

#[derive(Deserialize, JsonSchema)]
struct SlotPath {
    id: Uuid,
    /// poster, backdrop, logo or still, and of an artist also cutout, clearart,
    /// banner or wide. Covers and artist pictures use poster.
    slot: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PictureChoice")]
struct Choice {
    /// The `id` of a listed picture.
    picture: Option<String>,
    /// For the backdrop: those that change softly, at most 24. The first is the
    /// main one. `upload` in the first place keeps the uploaded one there.
    pictures: Option<Vec<String>>,
}

/// The backdrops that somebody chose together.
fn several(edits: &BTreeMap<String, String>) -> Vec<String> {
    edits
        .get(SEVERAL)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// Them in the order of the page: the main one, then the others.
fn order<'a>(main: Option<&'a String>, several: &'a [String]) -> impl Iterator<Item = &'a String> {
    let rest = several.iter().filter(move |one| Some(*one) != main);
    main.into_iter().chain(rest)
}

const SEVERAL: &str = "artwork_backdrops";

/// Save or remove the choice of one slot, then delete an upload that it replaced.
async fn save_slot(
    pool: &PgPool,
    actor: Uuid,
    id: Uuid,
    slot: &str,
    value: Option<&str>,
    // The backdrops chosen together. None leaves them as they are.
    several: Option<&[String]>,
    action: &'static str,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let kind = lock(&mut tx, id).await?;
    if !slots(&kind).contains(&slot) {
        return Err(invalid());
    }
    set_edit(&mut tx, id, &format!("artwork_{slot}"), value)
        .await
        .map_err(ApiError::unavailable)?;
    if slot == "backdrop"
        && let Some(several) = several
    {
        let list = (!several.is_empty()).then(|| serde_json::json!(several).to_string());
        set_edit(&mut tx, id, SEVERAL, list.as_deref())
            .await
            .map_err(ApiError::unavailable)?;
    }
    sqlx::query("UPDATE entities SET changed_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    crate::db::audit(&mut tx, Some(actor), action, id).await?;
    tx.commit().await?;
    if let Err(error) = prune_uploads(pool, id).await {
        tracing::warn!(target: "heya::http::admin::metadata::editor", %error, item = %id, "could not delete a replaced upload");
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn choose(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(SlotPath { id, slot }): Path<SlotPath>,
    Json(input): Json<Choice>,
) -> Result<StatusCode> {
    let actor = editor.item(&pool, id).await?;
    kind_of(&pool, id).await?;
    let mut conn = pool.acquire().await?;
    let record = record(&mut conn, id).await.map_err(ApiError::unavailable)?;
    drop(conn);
    // Never accept a URL from a client. Resolve the IDs against the saved record
    // and the files of the item.
    let listed = fields::artwork(&record, &BTreeMap::new());
    let files = beside(&pool, actor, id, &slot).await?;
    let resolve = |wanted: &str| {
        let listed = listed.iter().filter(|picture| picture.slot == slot);
        listed
            .map(|picture| (picture.id.as_str(), picture.value()))
            .chain(files.iter().map(|f| (f.value.as_str(), f.value.as_str())))
            .find(|(id, _)| *id == wanted)
            .map(|(_, value)| value.to_owned())
            .ok_or_else(invalid)
    };
    let action = "metadata.artwork_pinned";
    match (input.picture, input.pictures) {
        (Some(one), None) => {
            let value = resolve(&one)?;
            save_slot(&pool, actor, id, &slot, Some(&value), Some(&[]), action).await
        }
        (None, Some(ids)) if slot == "backdrop" && (1..=24).contains(&ids.len()) => {
            let mut main = None;
            let mut several: Vec<String> = Vec::new();
            for (place, one) in ids.iter().enumerate() {
                if place == 0 && one == "upload" {
                    main = sqlx::query_scalar(
                        "SELECT value FROM entity_fields
                         WHERE field_type='edit' AND entity_id=$1 AND key='artwork_backdrop' AND value LIKE 'upload:%'",
                    )
                    .bind(id)
                    .fetch_optional(&pool)
                    .await?;
                    if main.is_none() {
                        return Err(invalid());
                    }
                    continue;
                }
                let value = resolve(one)?;
                if !several.contains(&value) {
                    several.push(value);
                }
            }
            let main = main.or_else(|| several.first().cloned());
            save_slot(
                &pool,
                actor,
                id,
                &slot,
                main.as_deref(),
                Some(&several),
                action,
            )
            .await
        }
        _ => Err(invalid()),
    }
}

async fn upload(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(SlotPath { id, slot }): Path<SlotPath>,
    body: Bytes,
) -> Result<StatusCode> {
    let actor = editor.item(&pool, id).await?;
    if !slots(&kind_of(&pool, id).await?).contains(&slot.as_str()) {
        return Err(invalid());
    }
    let value = save_upload(id, body)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(invalid)?;
    let action = "metadata.artwork_uploaded";
    save_slot(&pool, actor, id, &slot, Some(&value), None, action).await
}

async fn remove(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(SlotPath { id, slot }): Path<SlotPath>,
) -> Result<StatusCode> {
    let actor = editor.item(&pool, id).await?;
    let action = "metadata.artwork_reset";
    save_slot(&pool, actor, id, &slot, None, Some(&[]), action).await
}
