//! Build display cards from the local catalog and typed inventory.
//! Browsing does not read provider documents or contact metadata services.
use super::{Item, SongPerformer};
use crate::keys::{Key, Scope};
use crate::library::{
    Kind,
    inventory::{
        self,
        facts::{self, FileFacts},
    },
};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};
use uuid::Uuid;

pub mod extras;

#[derive(Default, Serialize, JsonSchema)]
pub struct Display {
    overview: Option<String>,
    /// The language of an artist's biography, such as `da`. Only on the page
    /// of the artist, and absent when no source says it.
    #[serde(skip_serializing_if = "Option::is_none")]
    overview_language: Option<String>,
    /// Who to name, with a link, beside this text.
    #[serde(skip_serializing_if = "Option::is_none")]
    overview_source: Option<extras::Credit>,
    original_title: Option<String>,
    /// What a song or album is known as to people who do not read the script of
    /// its title, in the language of the library or in Latin letters. A source
    /// gives the name. Absent when the title can be read or no source has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    known_as: Option<String>,
    release_date: Option<String>,
    runtime_minutes: Option<i64>,
    tagline: Option<String>,
    genres: Vec<String>,
    ratings: Vec<DisplayRating>,
    rating: Option<f64>,
    /// The chosen sources. Answers name only the sized addresses in `artwork`.
    #[serde(skip)]
    poster: Option<String>,
    #[serde(skip)]
    pub backdrop: Option<String>,
    #[serde(skip)]
    logo: Option<String>,
    /// Files of the folder that only the page of the item shows, by role.
    #[serde(skip)]
    own: BTreeMap<&'static str, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    artwork: BTreeMap<String, String>,
    /// Who to name, with a link, beside a picture of `artwork`, by its role.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    artwork_sources: BTreeMap<String, extras::Credit>,
    pub details: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<Value>,
    /// Playable alternatives for the first part of this movie or episode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    video_versions: Vec<BrowseVideoVersion>,
    pages: Option<i64>,
    /// The installed native readers can open this source directly.
    #[serde(skip_serializing_if = "Option::is_none")]
    reader: Option<Reader>,
    release_type: Option<String>,
    /// Highest available source quality. PCM and lossless codecs use bit depth and kHz.
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<String>,
    #[serde(skip)]
    pub best_audio: Option<Uuid>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_lyrics: bool,
}

impl Display {
    /// The address of the picture of a role.
    pub fn picture(&self, role: &str) -> Option<&String> {
        self.artwork.get(role)
    }

    /// The addresses of its pictures, by role.
    pub(super) fn into_artwork(self) -> BTreeMap<String, String> {
        self.artwork
    }
}

/// The artwork of an item, for answers that list something else.
#[derive(Default, Serialize, JsonSchema)]
pub struct Art {
    #[serde(skip)]
    poster: Option<String>,
    #[serde(skip)]
    backdrop: Option<String>,
    #[serde(skip)]
    logo: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    artwork: BTreeMap<String, String>,
}

impl Art {
    /// Take from a parent what this item lacks.
    pub fn fill(&mut self, parent: Art) {
        self.poster = self.poster.take().or(parent.poster);
        self.backdrop = self.backdrop.take().or(parent.backdrop);
        self.logo = self.logo.take().or(parent.logo);
        for (slot, url) in parent.artwork {
            self.artwork.entry(slot).or_insert(url);
        }
    }
}

impl Display {
    pub fn art(&self) -> Art {
        Art {
            poster: self.poster.clone(),
            backdrop: self.backdrop.clone(),
            logo: self.logo.clone(),
            artwork: self.artwork.clone(),
        }
    }
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct BrowseVideoVersion {
    item_id: Uuid,
    file_id: Uuid,
    series_id: Option<Uuid>,
    label: String,
    hdr: bool,
}

/// Keep playback on the actual owner so that ticket checks and multipart
/// transitions cannot reach across libraries. Only the detail page needs this.
pub async fn video_versions(
    pool: &PgPool,
    user: Uuid,
    item: &mut Item,
    ids: &[Uuid],
) -> Result<(), super::ApiError> {
    if ids.len() == 1 && item.display.files.len() < 2 {
        return Ok(());
    }
    let choices: Vec<BrowseVideoVersion> = sqlx::query_as(concat!(
        "SELECT i.id AS item_id, f.id AS file_id, p.parent_id AS series_id,
                coalesce(v.hdr,false) AS hdr,
                concat_ws(' · ',nullif(ef.edition_label,''),
                    CASE WHEN v.width>=3840 OR v.height>=2160 THEN '4K'
                         WHEN v.height IS NOT NULL THEN v.height::text||'p' END,
                    upper(coalesce(v.codec,f.container)),CASE WHEN v.hdr THEN 'HDR' END,
                    CASE WHEN f.size_bytes>=1073741824 THEN round(f.size_bytes/1073741824.0,2)::text||' GiB'
                         ELSE round(f.size_bytes/1048576.0)::text||' MiB' END,
                    CASE WHEN cardinality($2::uuid[])>1 THEN l.name END) AS label
         FROM entities i JOIN entity_files ef ON ef.entity_id=i.id
         JOIN library_files f ON f.id=ef.file_id AND f.library_id=i.library_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         JOIN library_access g ON g.library_id=l.id AND g.account_id=$1
         LEFT JOIN entities p ON p.id=i.parent_id AND p.library_id=i.library_id
         LEFT JOIN LATERAL (SELECT width,height,codec,hdr FROM file_streams s
             WHERE s.file_id=f.id AND s.kind='video' ORDER BY width DESC NULLS LAST,stream_index LIMIT 1) v ON true
         WHERE i.available AND i.id=ANY($2) AND f.class='primary' AND ",
        available_source!("i.kind"),
        crate::rights::age_open!("i", "$1"),
        " AND ef.part_number=(SELECT min(part_number) FROM entity_files WHERE entity_id=i.id)
         ORDER BY i.id=$3 DESC, v.height DESC NULLS LAST, f.size_bytes DESC, f.id",
    ))
    .bind(user).bind(ids).bind(item.id).fetch_all(pool).await?;
    if choices.len() < 2 {
        return Ok(());
    }
    let others: Vec<_> = ids.iter().copied().filter(|id| *id != item.id).collect();
    if !others.is_empty() {
        let files: Vec<_> = choices
            .iter()
            .filter(|c| c.item_id != item.id)
            .map(|c| c.file_id)
            .collect();
        let mut facts = load_facts(pool, &files).await?;
        for mut source in display_sources(pool, &others).await? {
            if source.available && files.contains(&source.id) {
                source.probe = facts
                    .remove(&source.id)
                    .map(|f| f.probe)
                    .unwrap_or_default();
                item.display.files.push(source.compact(false));
            }
        }
    }
    item.display.video_versions = choices;
    Ok(())
}

#[derive(Serialize, JsonSchema)]
struct DisplayRating {
    source: String,
    value: f64,
    scale: f64,
    /// Original provider vote count, or null when unavailable.
    votes: Value,
}

#[derive(Serialize, JsonSchema)]
struct Reader {
    file_id: Uuid,
    format: ReaderFormat,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum ReaderFormat {
    Epub,
    Pdf,
    Cbz,
}

impl Display {
    pub(super) fn has_reader(&self) -> bool {
        self.reader.is_some()
    }

    pub fn has_cover(&self) -> bool {
        self.poster.is_some()
            || self.artwork.contains_key("cover")
            || self.artwork.contains_key("poster")
    }

    pub(super) fn set_reader(&mut self, file_id: Uuid, format: ReaderFormat, pages: Option<i64>) {
        self.reader = Some(Reader { file_id, format });
        self.pages = pages;
    }
}

impl ReaderFormat {
    pub(super) fn select(size: i64, probe: &Value) -> Option<Self> {
        // The native client opens the complete document in memory.
        if !(1..=256 * 1024 * 1024).contains(&size) {
            return None;
        }
        match probe["reader"].as_str()? {
            "epub" => Some(Self::Epub),
            "pdf" => Some(Self::Pdf),
            "cbz" => Some(Self::Cbz),
            _ => None,
        }
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) fn is_audiodb(host: &str) -> bool {
    matches!(host, "r2.theaudiodb.com" | "www.theaudiodb.com")
}

pub(super) fn image_url(image: &Value, slot: &str) -> Option<String> {
    let path = image["path"].as_str()?;
    if image["source"] == "tmdb" {
        let path = path.strip_prefix('/')?;
        if path.is_empty()
            || path.contains("..")
            || !path
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return None;
        }
        let size = match slot {
            "logo" => "w500",
            "backdrop" => "w1280",
            "still" => "w780",
            _ => "w342",
        };
        let name = path
            .strip_suffix(".svg")
            .map(|stem| format!("{stem}.png"))
            .unwrap_or_else(|| path.to_string());
        return Some(format!("https://image.tmdb.org/t/p/{size}/{name}"));
    }
    // A grid takes the small picture. The one of Discogs is 150 pixels, too
    // small for any place a poster or cover is drawn.
    let small = !matches!(image["source"].as_str(), Some("anilist" | "discogs"));
    let raw = if slot == "poster" && small {
        image["thumbnail"]
            .as_str()
            .filter(|s| s.starts_with("https://"))
            .unwrap_or(path)
    } else {
        path
    };
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if !matches!(
        host,
        "image.tmdb.org"
            | "artworks.thetvdb.com"
            | "static.tvmaze.com"
            | "s4.anilist.co"
            | "media.kitsu.app"
            | "assets.fanart.tv"
            | "i.discogs.com"
            | "resources.tidal.com"
            | "cdn-images.dzcdn.net"
            | "e-cdns-images.dzcdn.net"
            | "coverartarchive.org"
    ) && !host.ends_with(".mzstatic.com")
        && !is_audiodb(host)
    {
        return None;
    }
    // The archive stores full-resolution scans. Use its sized front cover
    // endpoint for a grid and let the detail API retain the original.
    if host == "coverartarchive.org" && slot == "poster" {
        let mut parts = url.path_segments()?;
        let kind = parts.next()?;
        if !matches!(kind, "release" | "release-group") {
            return None;
        }
        let id = Uuid::parse_str(parts.next()?).ok()?;
        return Some(format!("https://coverartarchive.org/{kind}/{id}/front-500"));
    }
    Some(url.to_string())
}

pub fn choose(images: &Value, slot: &str) -> Option<String> {
    let mut best = None;
    let mut score = None;
    for image in images.as_array()? {
        let category = image["category"].as_str().unwrap_or_default();
        let kind = match category {
            "poster" | "movieposter" | "tvposter" | "cover" | "profile" | "artistthumb"
            | "albumcover" | "entry_poster" | "front" => "poster",
            "backdrop" | "showbackground" | "moviebackground" | "artistbackground"
            | "background" | "banner" => "backdrop",
            "hdmovielogo" | "movielogo" | "hdtvlogo" | "logo" | "clearlogo" | "hdmusiclogo"
            | "musiclogo" => "logo",
            "still" | "thumb" => "still",
            "artwork"
                if image["path"]
                    .as_str()
                    .is_some_and(|p| p.contains("/posters/")) =>
            {
                "poster"
            }
            "artwork"
                if image["path"]
                    .as_str()
                    .is_some_and(|p| p.contains("/backgrounds/")) =>
            {
                "backdrop"
            }
            _ => continue,
        };
        if kind != slot {
            continue;
        }
        let language = image["language"].as_str().unwrap_or("");
        let language_score = match (slot, language) {
            ("backdrop", "" | "00" | "und") => 4,
            (_, "en" | "en-US") => 3,
            (_, "" | "00" | "und") => 2,
            _ => 1,
        };
        let rank = (
            language_score,
            !matches!(category, "entry_poster" | "banner"),
            // It fills gaps, and replaces nothing.
            image["source"] != "audiodb",
            image["source"] == "tmdb",
            image["likes"].as_u64().unwrap_or(0),
            image["width"].as_u64().unwrap_or(0),
        );
        if score.is_none_or(|old| rank > old)
            && let Some(url) = image_url(image, slot)
        {
            score = Some(rank);
            best = Some(url);
        }
    }
    best
}

// Fill display-only fields from the on-disk edition for a detail request.
pub fn apply(item: &mut Item, record: &Value, edits: &Value) {
    let d = &mut item.display;
    let info = &record["detail"]["data"];
    d.overview = text(&edits["overview"])
        .or_else(|| text(&edits["summary"]))
        .or_else(|| d.overview.take())
        .or_else(|| text(&record["overview"]));
    d.original_title = d
        .original_title
        .take()
        .or_else(|| text(&record["original_title"]));
    d.tagline = d.tagline.take().or_else(|| text(&info["tagline"]));
    d.release_date = d.release_date.take().or_else(|| text(&record["date"]));
    d.runtime_minutes = d
        .runtime_minutes
        .or_else(|| info["runtime"].as_i64())
        .or_else(|| info["runtimes"][0].as_i64());
    // An edited list wins, also when it is empty.
    if d.genres.is_empty() && edits["genre"].is_null() {
        d.genres = record["genres"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(text)
            .collect();
    }
    let mut provider_rating = None;
    for r in record["ratings"].as_array().into_iter().flatten() {
        if let (Some(value), Some(scale)) = (r["value"].as_f64(), r["scale"].as_f64())
            && scale > 0.0
            && value > 0.0
        {
            let source = match r["system"].as_str().unwrap_or_default() {
                "Internet Movie Database" | "imdb" => "IMDb",
                "TMDB" => "TMDb",
                label => label,
            };
            if provider_rating.is_none() || source == "IMDb" {
                provider_rating = Some((10.0 * value / scale).clamp(0.0, 10.0));
            }
            if let Some(existing) = d.ratings.iter_mut().find(|r| r.source == source) {
                existing.votes = r["votes"].clone();
                continue;
            }
            d.ratings.push(DisplayRating {
                source: source.into(),
                value,
                scale,
                votes: r["votes"].clone(),
            });
        }
    }
    d.rating = d.rating.or(provider_rating);
    let book = matches!(item.kind.as_str(), "book" | "audiobook");
    if !d.details.is_object() {
        d.details = json!({});
    }
    if book && record["detail"]["kind"].as_str() == Some(item.kind.as_str()) {
        for key in [
            "format",
            "publisher",
            "edition",
            "language",
            "published",
            "openlibrary_work",
        ] {
            if d.details[key].is_null()
                && let Some(value) = text(&info[key])
            {
                d.details[key] = json!(value);
            }
        }
        for key in ["authors", "narrators"] {
            let names: Vec<_> = info[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(text)
                .collect();
            if !names.is_empty() && d.details[key].is_null() {
                if key == "authors" && item.creator.is_none() {
                    item.creator = Some(names.join(", "));
                }
                d.details[key] = json!(names);
            }
        }
        for key in ["isbn", "openlibrary", "asin"] {
            if d.details[key].is_null()
                && let Some(value) = text(&record["ids"][key])
            {
                d.details[key] = json!(value);
            }
        }
    }
    for (from, to) in [
        ("category", "category"),
        ("area", "area"),
        ("budget", "budget"),
        ("revenue", "revenue"),
        ("status", "status"),
        ("original_language", "language"),
        ("keywords", "keywords"),
        ("countries", "countries"),
    ] {
        if d.details[to].is_null() && !info[from].is_null() {
            d.details[to] = info[from].clone();
        }
    }
    if info["seasons"].is_i64() && info["episodes"].is_i64() {
        d.details["total"] = json!({"seasons":info["seasons"],"episodes":info["episodes"]});
    }
    let art = &record["artwork"];
    if d.poster.is_none() {
        d.poster = choose(art, "poster");
    }
    if d.backdrop.is_none() {
        let slot = if item.kind == "episode" {
            "still"
        } else {
            "backdrop"
        };
        d.backdrop = choose(art, slot);
    }
    if d.logo.is_none() {
        d.logo = choose(art, "logo");
    }
}

#[derive(sqlx::FromRow)]
struct CatalogDetails {
    id: Uuid,
    release_date: Option<String>,
    duration_ms: Option<i64>,
    rating: Option<f32>,
    release_type: Option<String>,
    status: Option<String>,
    overview: Option<String>,
}

/// Fill what the catalog knows of each item in columns of its own.
async fn catalog_fields(pool: &PgPool, items: &mut HashMap<Uuid, &mut Item>) -> sqlx::Result<()> {
    let ids: Vec<_> = items.keys().copied().collect();
    let fields = sqlx::query_as::<_, CatalogDetails>(
        "SELECT e.id,to_char(e.release_date,'YYYY-MM-DD') AS release_date,e.duration_ms,e.rating,
                CASE WHEN s.kind='album' THEN s.release_type END AS release_type,
                CASE WHEN s.kind='series' THEN s.status END AS status,
                coalesce(nullif(btrim(o.value),''),nullif(btrim(summary.value),'')) AS overview
         FROM entities e LEFT JOIN entity_specs s ON s.id=e.id AND s.kind=e.kind AND s.kind IN ('album','series')
         LEFT JOIN entity_fields o ON o.field_type='edit' AND o.entity_id=e.id AND o.key='overview'
         LEFT JOIN entity_fields summary ON summary.field_type='edit' AND summary.entity_id=e.id AND summary.key='summary'
         WHERE e.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for row in fields {
        let Some(item) = items.get_mut(&row.id) else {
            continue;
        };
        let display = &mut item.display;
        if !display.details.is_object() {
            display.details = json!({});
        }
        display.overview = row.overview;
        display.release_date = row.release_date;
        if matches!(item.kind.as_str(), "movie" | "tv" | "anime" | "episode") {
            display.runtime_minutes = row
                .duration_ms
                .filter(|ms| *ms >= 60_000)
                .map(|ms| ms / 60_000);
        }
        display.rating = row.rating.map(|value| f64::from(value) / 10.0);
        display.release_type = row
            .release_type
            .as_deref()
            .and_then(|kind| match kind.to_ascii_lowercase().as_str() {
                "album" => Some("Album"),
                "single" => Some("Single"),
                "ep" => Some("EP"),
                _ => None,
            })
            .map(str::to_owned);
        if let Some(status) = row.status {
            display.details["status"] = json!(status);
        }
    }
    let ratings =
        sqlx::query_as::<_, (Uuid, String, Option<String>)>(sqlx::AssertSqlSafe(format!(
            "SELECT b.id,certification.value,certification.country FROM entities b{}
             WHERE b.id=ANY($1) AND certification.value IS NOT NULL",
            crate::metadata::RATING
        )))
        .bind(&ids)
        .fetch_all(pool)
        .await?;
    for (id, rating, country) in ratings {
        if let Some(item) = items.get_mut(&id) {
            item.content_rating = Some(rating);
            item.content_rating_country = country;
        }
    }
    Ok(())
}

/// Return the downloaded artwork of movies and series. The files beside the
/// media come first, so the caller adds these images after them.
async fn catalog_details(
    pool: &PgPool,
    items: &mut HashMap<Uuid, &mut Item>,
) -> sqlx::Result<Vec<(Uuid, &'static str, String)>> {
    let ids: Vec<_> = items.keys().copied().collect();
    let details = sqlx::query_as::<_, (Uuid, String, String, bool)>(
        "SELECT entity_id,key,value,ordinal<0 FROM (
            SELECT entity_id,key,value,ordinal FROM entity_fields WHERE field_type='detail' AND entity_id=ANY($1)
            UNION ALL
            SELECT entity_id,key,value,-1 FROM entity_fields WHERE field_type='edit' AND entity_id=ANY($1)
                AND key IN ('artwork_poster','artwork_backdrop','artwork_logo','artwork_still')
         ) fields WHERE key IN ('overview','original_title','country','studio',
                     'genre','tagline','network','publisher','label','pages','language',
                     'rating_imdb','isbn','openlibrary','asin','artwork_poster','artwork_backdrop',
                     'artwork_logo','artwork_still','artwork_cover','artwork_portrait')
         ORDER BY entity_id,ordinal<0 DESC,key,ordinal",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut downloaded = Vec::new();
    for (id, key, value, chosen) in details {
        let Some(item) = items.get_mut(&id) else {
            continue;
        };
        let Ok(parsed) = Key::lookup(Scope::Entity, &key).and_then(|key| key.parse(&value)) else {
            continue;
        };
        let Some(value) = parsed.public_text() else {
            continue;
        };
        let display = &mut item.display;
        match key.as_str() {
            "overview" => {
                display.overview.get_or_insert_with(|| value.to_owned());
            }
            "original_title" => {
                display
                    .original_title
                    .get_or_insert_with(|| value.to_owned());
            }
            "country" => append_detail(&mut display.details["countries"], json!(value)),
            "studio" => append_detail(&mut display.details["studios"], json!(value)),
            "genre" => display.genres.push(value.to_owned()),
            "tagline" => {
                display.tagline.get_or_insert_with(|| value.to_owned());
            }
            "pages" => {
                display.pages = display.pages.or_else(|| value.parse().ok());
            }
            "rating_imdb" if display.ratings.is_empty() => {
                if let Ok(value) = value.parse() {
                    display.rating = Some(value);
                    display.ratings.push(DisplayRating {
                        source: "IMDb".into(),
                        value,
                        scale: 10.0,
                        votes: Value::Null,
                    });
                }
            }
            "network" => append_detail(&mut display.details["networks"], json!(value)),
            "publisher" | "label" | "language" | "isbn" | "openlibrary" | "asin"
                if display.details[key.as_str()].is_null() =>
            {
                display.details[key.as_str()] = json!(value);
            }
            "artwork_poster" | "artwork_cover" | "artwork_portrait" | "artwork_backdrop"
            | "artwork_still" | "artwork_logo" => {
                let (slot, place) = match key.as_str() {
                    "artwork_backdrop" if item.kind != "episode" => {
                        ("backdrop", &mut display.backdrop)
                    }
                    "artwork_still" if item.kind == "episode" => ("still", &mut display.backdrop),
                    "artwork_logo" => ("logo", &mut display.logo),
                    "artwork_backdrop" | "artwork_still" => continue,
                    _ => ("poster", &mut display.poster),
                };
                let video = matches!(
                    item.kind.as_str(),
                    "movie" | "tv" | "anime" | "season" | "episode"
                );
                if video && !chosen {
                    if let Some(url) = stored_art(value, slot) {
                        downloaded.push((id, slot, url));
                    }
                } else if place.is_none() {
                    *place = stored_art(value, slot);
                }
            }
            _ => {}
        }
    }
    Ok(downloaded)
}

/// The address of the stored picture of an item, as browse answers name it.
pub fn art_address(item: Uuid, slot: &str, path: &str) -> Option<String> {
    let source = stored_art(path, slot)?;
    let width = if slot == "backdrop" { 1280 } else { 480 };
    Some(super::artwork::preview_url(item, slot, width, &source))
}

fn stored_art(path: &str, slot: &str) -> Option<String> {
    // An uploaded picture or an own file has a server identity instead of a provider address.
    if path.starts_with("upload:") || path.starts_with("file:") {
        return Some(path.to_owned());
    }
    let source = if path.starts_with('/') { "tmdb" } else { "" };
    image_url(&json!({"path":path,"source":source}), slot)
}

fn append_detail(value: &mut Value, entry: Value) {
    if let Some(list) = value.as_array_mut() {
        list.push(entry);
    } else {
        *value = json!([entry]);
    }
}

async fn book_credits(pool: &PgPool, items: &mut HashMap<Uuid, &mut Item>) -> sqlx::Result<()> {
    let ids: Vec<_> = items
        .values()
        .filter(|row| matches!(row.kind.as_str(), "book" | "audiobook"))
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let credits = sqlx::query_as::<_, (Uuid, String, Vec<String>)>(
        "SELECT c.entity_id,c.role,array_agg(p.name ORDER BY c.ordinal,p.name,p.id)
         FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id
         WHERE c.entity_id=ANY($1) AND c.role IN ('author','narrator') GROUP BY c.entity_id,c.role",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for (id, role, names) in credits {
        let Some(item) = items.get_mut(&id) else {
            continue;
        };
        if role == "author" {
            item.creator = Some(names.join(", "));
            item.display.details["authors"] = json!(names);
        } else {
            item.display.details["narrators"] = json!(names);
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct PersonCredit {
    role: String,
    person_id: Uuid,
    name: String,
    photo: Option<String>,
    character: Option<String>,
    job: Option<String>,
}

pub async fn detail_credits(pool: &PgPool, item: &mut Item) -> sqlx::Result<()> {
    if !matches!(item.kind.as_str(), "movie" | "tv" | "anime" | "episode") {
        return Ok(());
    }
    let credits = sqlx::query_as::<_, PersonCredit>(
        "SELECT c.role,p.id AS person_id,p.name,p.photo,c.character,c.job
         FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id
         WHERE c.entity_id=$1 AND c.role IN ('cast','crew') ORDER BY c.ordinal,p.id,c.job",
    )
    .bind(item.id)
    .fetch_all(pool)
    .await?;
    for credit in credits {
        let list = &mut item.display.details[credit.role.as_str()];
        let limit = if credit.role == "cast" { 60 } else { 40 };
        if list.as_array().is_some_and(|rows| rows.len() >= limit) {
            continue;
        }
        let mut row = json!({"person":credit.person_id,"name":credit.name});
        for (key, value) in [
            (
                "photo",
                credit
                    .photo
                    .and_then(|source| super::artwork::person_portrait(credit.person_id, &source)),
            ),
            ("character", credit.character),
            ("job", credit.job),
        ] {
            if let Some(value) = value {
                row[key] = json!(value);
            }
        }
        append_detail(list, row);
    }
    Ok(())
}

/// Removes what says nothing: null, an empty object and "no attached picture".
fn leave_out_empty(value: &mut Value) {
    match value {
        Value::Object(fields) => fields.retain(|key, value| {
            leave_out_empty(value);
            !(value.is_null()
                || value.as_object().is_some_and(|object| object.is_empty())
                || key == "attached_pic" && *value == 0)
        }),
        Value::Array(values) => values.iter_mut().for_each(leave_out_empty),
        _ => {}
    }
}

#[derive(sqlx::FromRow)]
struct Source {
    item_id: Uuid,
    id: Uuid,
    library_path_id: Uuid,
    kind: String,
    position: i32,
    path: String,
    size_bytes: i64,
    modified_at: chrono::DateTime<chrono::Utc>,
    available: bool,
    #[sqlx(skip)]
    probe: Value,
}
impl Source {
    fn version(&self) -> i64 {
        self.modified_at.timestamp_nanos_opt().unwrap_or_default()
    }

    fn identity(&self) -> String {
        format!("file:{}:{}:{}", self.id, self.size_bytes, self.version())
    }

    /// A `card` names only what is there: a list holds many files, and their
    /// streams have mostly empty fields.
    fn compact(&self, card: bool) -> Value {
        let streams:Vec<_>=self.probe["streams"].as_array().into_iter().flatten().filter_map(|s|{
            if !matches!(s["codec_type"].as_str(),Some("video"|"audio"|"subtitle")) {return None;}
            Some(json!({"codec_type":s["codec_type"],"codec_name":s["codec_name"],"width":s["width"],"height":s["height"],
              "channels":s["channels"],"channel_layout":s["channel_layout"],"tags":{"language":s["tags"]["language"],"title":s["tags"]["title"]},
              "disposition":{"attached_pic":s["disposition"]["attached_pic"]}}))
        }).collect();
        let extension = self
            .path
            .rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default();
        let mut probe =
            json!({"format":{"duration":self.probe["format"]["duration"]},"streams":streams});
        if card {
            leave_out_empty(&mut probe);
        }
        json!({"id":self.id,"position":self.position,"extension":extension,"size_bytes":self.size_bytes,
               "available":self.available,"markers":[],"probe":probe})
    }
}

type Artwork = HashMap<(Uuid, String), Vec<(String, String, String)>>;
fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

// Use the same directory for the indexed lookup and for assigning artwork.
// A source uses the database kind `series` for both TV and anime.
fn artwork_target<'a>(kind: &str, path: &'a str) -> (&'a str, &'a str) {
    let directory = folder(path);
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .rsplit_once('.')
        .map_or("", |(s, _)| s);
    let series = matches!(kind, "series" | "tv" | "anime" | "season");
    let above = folder(directory);
    let parent = if kind == "artist"
        || (series
            && directory.rsplit('/').next().is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.starts_with("season") || s == "specials" || s == "extras"
            })) {
        above
    } else {
        directory
    };
    (parent, stem)
}

fn artwork_range(kind: &str, path: &str) -> Option<(String, String)> {
    if kind == "track" {
        return None;
    }
    let (parent, stem) = artwork_target(kind, path);
    // In a shared root, only artwork named for this file is eligible. An
    // episode likewise only consumes its own thumbnail, even in a subfolder.
    if parent.is_empty() || kind == "episode" {
        if stem.is_empty() {
            return None;
        }
        let base = if parent.is_empty() {
            stem.to_owned()
        } else {
            format!("{parent}/{stem}")
        };
        return Some((format!("{base}-"), format!("{base}.")));
    }
    // library_files.path uses C collation. '0' immediately follows '/', and
    // '.' immediately follows '-', so both upper bounds exclude sibling names.
    Some((format!("{parent}/"), format!("{parent}0")))
}

fn local(item: &mut Item, source: &Source, art: &Artwork) {
    let (parent, stem) = artwork_target(&source.kind, &source.path);
    let d = &mut item.display;
    for (asset, name, url) in art
        .get(&(source.library_path_id, parent.to_owned()))
        .into_iter()
        .flatten()
    {
        let own = !stem.is_empty() && name.starts_with(&format!("{stem}-"));
        if parent.is_empty() && !own {
            continue;
        }
        match (item.kind.as_str(), asset.as_str()) {
            ("episode", "thumb") if own => {
                d.backdrop.get_or_insert_with(|| url.clone());
            }
            ("episode", _) | ("track", _) => (),
            ("season", "season_poster")
                if item.number.is_some_and(|n| {
                    let name = name.to_lowercase();
                    name == format!("season{n:02}-poster")
                        || n == 0 && name == "season-specials-poster"
                }) =>
            {
                d.poster.get_or_insert_with(|| url.clone());
            }
            ("season", _) => (),
            (_, "poster")
                if own
                    || matches!(
                        name.to_lowercase().as_str(),
                        "poster" | "cover" | "folder" | "primary"
                    ) =>
            {
                d.poster.get_or_insert_with(|| url.clone());
            }
            (_, "backdrop") => {
                d.backdrop.get_or_insert_with(|| url.clone());
            }
            (_, "logo") => {
                d.logo.get_or_insert_with(|| url.clone());
            }
            (kind, asset) => {
                if let Some(slot) = extras::own_kind(kind, asset, name)
                    && (own || !name.contains('-'))
                {
                    d.own.entry(slot).or_insert_with(|| url.clone());
                }
            }
        }
    }
}

pub async fn load_facts(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, FileFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut conn = pool.acquire().await?;
    facts::load(&mut conn, ids).await.map_err(|error| {
        error
            .downcast::<sqlx::Error>()
            .unwrap_or_else(|error| sqlx::Error::Protocol(error.to_string()))
    })
}

pub fn positive(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

// Rank complete streams so rate and depth always describe the same file.
struct AudioQuality<'a> {
    file: Uuid,
    codec: &'a str,
    depth: Option<u32>,
    hz: Option<u32>,
    bps: Option<u32>,
}

impl<'a> AudioQuality<'a> {
    fn from_probe(file: Uuid, probe: &'a Value) -> Option<Self> {
        let stream = probe["streams"]
            .as_array()?
            .iter()
            .find(|stream| stream["codec_type"] == "audio")?;
        Some(Self {
            file,
            codec: stream["codec_name"].as_str()?,
            depth: positive(&stream["bits_per_raw_sample"])
                .or_else(|| positive(&stream["bits_per_sample"])),
            hz: positive(&stream["sample_rate"]),
            bps: positive(&stream["bit_rate"]),
        })
    }

    fn rank(
        &self,
    ) -> (
        bool,
        Option<u32>,
        Option<u32>,
        Option<u32>,
        std::cmp::Reverse<Uuid>,
    ) {
        (
            matches!(self.codec, "flac" | "alac" | "wavpack" | "ape")
                || self.codec.starts_with("pcm_"),
            self.depth,
            self.hz,
            self.bps,
            std::cmp::Reverse(self.file),
        )
    }
}

fn video_quality(item: &mut Item, probe: &Value) {
    for stream in probe["streams"].as_array().into_iter().flatten() {
        match stream["codec_type"].as_str() {
            Some("audio") => {
                item.atmos |= [&stream["profile"], &stream["tags"]["title"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .any(|value| value.to_ascii_lowercase().contains("atmos"));
            }
            Some("video") if stream["disposition"]["attached_pic"].as_i64() != Some(1) => {
                let height = positive(&stream["height"]).unwrap_or(0);
                let width = positive(&stream["width"]).unwrap_or(0);
                let resolution = if height >= 2160 || width >= 3840 {
                    2160
                } else if height >= 1080 || width >= 1920 {
                    1080
                } else if height >= 720 || width >= 1280 {
                    720
                } else {
                    height
                };
                let previous = item
                    .resolution
                    .as_deref()
                    .and_then(|label| label.strip_suffix('p'))
                    .and_then(|height| height.parse().ok())
                    .unwrap_or(0);
                if resolution > previous {
                    item.resolution = Some(format!("{resolution}p"));
                }
                item.dolby_vision |= crate::library::probe::dolby_vision(stream).is_some();
                for data in stream["side_data_list"].as_array().into_iter().flatten() {
                    let kind = data["side_data_type"].as_str().unwrap_or_default();
                    item.dolby_vision |= kind.contains("DOVI") || kind.contains("Dolby Vision");
                    item.hdr10_plus |= kind.contains("HDR10+") || kind.contains("SMPTE2094-40");
                }
                item.hdr |= item.dolby_vision
                    || item.hdr10_plus
                    || stream["hdr"] == true
                    || matches!(
                        stream["color_transfer"].as_str(),
                        Some("smpte2084" | "arib-std-b67")
                    );
            }
            _ => {}
        }
    }
}

pub fn audio_label(codec: &str, depth: Option<u32>, hz: Option<u32>, bps: Option<u32>) -> String {
    let name = if codec.starts_with("pcm_") {
        "PCM".to_owned()
    } else {
        codec.to_ascii_uppercase()
    };
    match (name.as_str(), depth, hz, bps) {
        ("FLAC" | "ALAC" | "PCM", Some(bits), Some(rate), _) => {
            format!("{name} {bits}/{}", f64::from(rate) / 1000.0)
        }
        ("FLAC" | "ALAC" | "PCM", _, _, _) => name,
        (_, _, _, Some(rate)) if rate >= 1000 => {
            format!("{name} {}", rate.saturating_add(500) / 1000)
        }
        _ => name,
    }
}

async fn display_sources(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Source>> {
    sqlx::query_as(concat!(
        "SELECT i.id AS item_id,f.id,f.library_path_id,i.kind,s.part_number AS position,
                f.path,f.size_bytes,f.modified_at,",
        available_source!("i.kind"),
        " AS available
         FROM entities i JOIN LATERAL (
             SELECT ef.file_id,ef.part_number FROM entity_files ef WHERE ef.entity_id=i.id
             UNION ALL
             -- An album gives its picture and sound from at most 1,000 songs, far
             -- more than one holds. A heap of unsorted songs can be one \"album\".
             (SELECT ef.file_id,ef.part_number FROM entities track
             JOIN entity_files ef ON ef.entity_id=track.id
             WHERE i.kind='album' AND track.parent_id=i.id AND track.library_id=i.library_id
               AND track.kind='track' AND track.available
             LIMIT 1000)
             UNION ALL
             -- One file of the first child that has any, without reading the rest.
             -- LATERAL walks each sorted list row by row, so LIMIT 1 is the first in
             -- that order. A plain join would read and sort whole seasons.
             (SELECT first.file_id,first.part_number FROM (
                 SELECT c.id FROM entities c
                 WHERE i.kind IN ('series','artist','season') AND c.parent_id=i.id
                   AND c.library_id=i.library_id AND c.available
                 ORDER BY c.kind,c.id OFFSET 0) child
              CROSS JOIN LATERAL (
                 SELECT ef.file_id,ef.part_number FROM (
                     SELECT x.id FROM (
                         SELECT l.id FROM entities l
                         WHERE i.kind IN ('series','artist') AND l.parent_id=child.id
                           AND l.library_id=i.library_id AND l.available
                         UNION ALL SELECT child.id WHERE i.kind='season'
                             OR NOT EXISTS(SELECT FROM entities l WHERE l.parent_id=child.id
                                 AND l.library_id=i.library_id AND l.available)
                     ) x ORDER BY x.id OFFSET 0
                 ) leaf
                 CROSS JOIN LATERAL (
                     SELECT own.file_id,own.part_number FROM entity_files own
                     JOIN library_files candidate ON candidate.id=own.file_id AND candidate.status='ok'
                     JOIN library_paths root ON root.id=candidate.library_path_id AND root.library_id=i.library_id
                     WHERE own.entity_id=leaf.id ORDER BY own.part_number,own.file_id LIMIT 1) ef
                 LIMIT 1) first
              LIMIT 1)
         ) s ON true
         JOIN library_files f ON f.id=s.file_id AND f.status<>'missing'
         JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=i.library_id
         WHERE i.id=ANY($1) AND i.available ORDER BY s.part_number,(f.probed_at IS NOT NULL) DESC,f.id",
    ))
    .bind(ids)
    .fetch_all(pool)
    .await
}

async fn local_artwork(
    pool: &PgPool,
    sources: &[Source],
) -> sqlx::Result<(Artwork, HashMap<String, String>)> {
    let ranges: BTreeSet<_> = sources
        .iter()
        .filter_map(|src| Some((src.library_path_id, artwork_range(&src.kind, &src.path)?)))
        .collect();
    if ranges.is_empty() {
        return Ok((Artwork::new(), HashMap::new()));
    }
    let (paths, (lower, upper)): (Vec<_>, (Vec<_>, Vec<_>)) = ranges.into_iter().unzip();
    // OFFSET 0 keeps each lateral range scan parameterized even when SQLx
    // switches to a generic plan. Filter descendants only inside that range.
    let images =
        sqlx::query_as::<_, (Uuid, Uuid, String, Kind, chrono::DateTime<chrono::Utc>, i64)>(
            "SELECT f.library_path_id,f.id,f.path,lib.kind,f.modified_at,f.size_bytes
         FROM unnest($1::uuid[],$2::text[],$3::text[]) dirs(root_id,lo,hi)
         JOIN library_paths root ON root.id=dirs.root_id
         JOIN libraries lib ON lib.id=root.library_id AND lib.removed_at IS NULL
             AND NOT EXISTS (SELECT FROM libraries_config c WHERE c.library_id=lib.id
                 AND c.library_path_id IS NULL AND c.key='use_local_data' AND c.value='false')
         CROSS JOIN LATERAL (
             SELECT library_path_id,id,path,modified_at,size_bytes FROM library_files
             WHERE library_path_id=dirs.root_id AND status='ok' AND class='artwork'
               AND path >= dirs.lo AND path < dirs.hi
               AND strpos(substr(path,length(dirs.lo)+1),'/')=0
             OFFSET 0
         ) f
         ORDER BY length(f.path),f.path,f.id",
        )
        .bind(paths)
        .bind(lower)
        .bind(upper)
        .fetch_all(pool)
        .await?;
    let mut art = Artwork::new();
    let mut identities = HashMap::new();
    for (root, id, path, kind, modified_at, size) in images {
        let Some((_, Some(role))) = inventory::classify(kind, Path::new(&path)) else {
            continue;
        };
        let version = modified_at.timestamp_nanos_opt().unwrap_or_default();
        let url = format!("/v1/files/{id}/artwork?v={version:x}");
        // Two stem prefixes can overlap, or an episode can share a folder
        // with a full-directory request. Preserve the first ordered result.
        if identities
            .insert(url.clone(), format!("file:{id}:{size}:{version}"))
            .is_some()
        {
            continue;
        }
        let name = Path::new(&path)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        art.entry((root, folder(&path).to_owned()))
            .or_default()
            .push((role.to_owned(), name.to_owned(), url));
    }
    Ok((art, identities))
}

async fn music_creators(pool: &PgPool, items: &mut HashMap<Uuid, &mut Item>) -> sqlx::Result<()> {
    let tracks: Vec<_> = items
        .values()
        .filter(|row| row.kind == "track")
        .map(|row| row.id)
        .collect();
    if tracks.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query_as::<_, (Uuid, Uuid, String)>(
        "SELECT c.entity_id,a.id,a.display_title
         FROM item_credits c JOIN entities track ON c.credit_type='artist' AND track.id=c.entity_id
         JOIN entities a ON a.id=c.artist_id AND a.library_id=track.library_id AND a.available
         LEFT JOIN LATERAL (
             SELECT min(k.ordinal) AS place FROM music_contributors k
             WHERE k.entity_id=c.entity_id AND k.source='local' AND k.role='performer'
               AND lower(k.name) IN (lower(a.title),lower(a.display_title))
         ) tag ON c.position IS NULL
         WHERE c.entity_id=ANY($1) AND c.role='performer'
         ORDER BY c.entity_id,coalesce(c.position,tag.place),a.sort_title,a.id",
    )
    .bind(tracks)
    .fetch_all(pool)
    .await?;
    for (song, id, title) in rows {
        let Some(item) = items.get_mut(&song) else {
            continue;
        };
        item.creator = Some(match &item.creator {
            Some(before) if !item.performers.is_empty() => format!("{before}, {title}"),
            _ => title.clone(),
        });
        item.performers.push(SongPerformer { id, title });
    }
    Ok(())
}

pub async fn decorate(
    pool: &PgPool,
    user: Uuid,
    items: &mut [Item],
    flat: bool,
) -> sqlx::Result<()> {
    decorate_selection(pool, user, items, flat, Facts::All, &mut Default::default()).await
}

/// Which items need everything that is known about their files. A list shows no
/// more than the picture and length of a video, which have columns of their own.
#[derive(Clone, Copy)]
pub enum Facts {
    All,
    /// One item and, when it is an album, its songs.
    Of(Option<Uuid>),
    /// Nothing but the pictures of films, shows, seasons and episodes, for an
    /// answer that reads the rest itself.
    Pictures,
}

impl Facts {
    fn wanted(self, item: &Item) -> bool {
        match self {
            // Few in number, and their page count and format come from the probe.
            _ if item.kind == "book" => true,
            Self::All => true,
            Self::Of(None) | Self::Pictures => false,
            Self::Of(root) => {
                Some(item.id) == root || (item.kind == "track" && item.parent_id == root)
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct StreamRow {
    file_id: Uuid,
    duration_ms: Option<i64>,
    kind: Option<String>,
    attached_pic: bool,
    channel_layout: Option<String>,
    color_transfer: Option<String>,
    codec: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    channels: Option<i32>,
    language: Option<String>,
    title: Option<String>,
    hdr: bool,
    dolby: bool,
    plus: bool,
    atmos: bool,
    bitrate_bps: Option<i64>,
    bits_per_raw_sample: Option<String>,
    bits_per_sample: Option<String>,
    sample_rate: Option<String>,
}

/// Read the streams used for quality flags and file cards. Full item lists also
/// return embedded subtitles, channel layouts and the recorded cover flag.
async fn card_facts(
    pool: &PgPool,
    files: &[Uuid],
    all: bool,
) -> sqlx::Result<HashMap<Uuid, Value>> {
    let mut cards = HashMap::<Uuid, (Option<i64>, Vec<Value>)>::new();
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<StreamRow> = sqlx::query_as(concat!(
        "SELECT f.id AS file_id,f.duration_ms::bigint AS duration_ms,s.kind,s.codec,s.width,s.height,
                s.channels,s.language,s.bitrate_bps,
                CASE WHEN $2 THEN coalesce(d.tag_title,s.title) ELSE s.title END AS title,
                CASE WHEN $2 THEN s.color_transfer END AS color_transfer,
                CASE WHEN $2 THEN d.channel_layout END AS channel_layout,
                (NOT $2 AND s.hdr) IS TRUE AS hdr,(d.attached_pic='true') IS TRUE AS attached_pic,
                d.bits_per_raw_sample,d.bits_per_sample,d.sample_rate,
                d.dv_profile IS NOT NULL OR ($2 AND d.dv_level IS NOT NULL) OR (d.codec_tag_string IN ",
        crate::library::probe::dolby_vision_tags!(),
        ") IS TRUE AS dolby,(d.hdr10plus='true') IS TRUE AS plus,
                (d.profile ILIKE '%atmos%') IS TRUE AS atmos
         FROM library_files f LEFT JOIN file_streams s ON s.file_id=f.id AND s.source='embedded'
         LEFT JOIN file_stream_facts d ON d.file_id=s.file_id AND d.ordinal=s.stream_index
         WHERE f.id=ANY($1) AND ($2 OR s.kind<>'subtitle')
         ORDER BY f.id,s.stream_index"
    ))
    .bind(files)
    .bind(all)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let card = cards.entry(row.file_id).or_default();
        card.0 = row.duration_ms;
        let Some(kind) = row.kind else { continue };
        let cover = if all {
            row.attached_pic
        } else {
            kind == "video"
                && matches!(
                    row.codec.as_deref(),
                    Some("mjpeg" | "png" | "bmp" | "gif" | "webp" | "tiff")
                )
        };
        card.1.push(json!({
            "codec_tag_string": row.dolby.then_some("dvh1"),
            "side_data_list": row.plus.then_some([json!({"side_data_type": "HDR10+"})]),
            "profile": row.atmos.then_some("Atmos"),
            "bit_rate": row.bitrate_bps, "sample_rate": row.sample_rate,
            "bits_per_raw_sample": row.bits_per_raw_sample, "bits_per_sample": row.bits_per_sample,
            "codec_type": kind, "codec_name": row.codec, "width": row.width,
            "channel_layout": row.channel_layout, "color_transfer": row.color_transfer,
            "height": row.height, "channels": row.channels, "hdr": row.hdr,
            "tags": {"language": row.language, "title": row.title},
            "disposition": {"attached_pic": i32::from(cover)},
        }));
    }
    Ok(cards
        .into_iter()
        .map(|(file, (length, streams))| {
            let seconds = length.map(|ms| format!("{:.3}", ms as f64 / 1000.0));
            (
                file,
                json!({"format": {"duration": seconds}, "streams": streams}),
            )
        })
        .collect())
}

pub async fn decorate_selection(
    pool: &PgPool,
    user: Uuid,
    items: &mut [Item],
    flat: bool,
    wanted: Facts,
    selection: &mut super::reading::Selection,
) -> sqlx::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    super::music_lookup::credit_videos(pool, user, items).await?;
    let pictures = matches!(wanted, Facts::Pictures);
    let ids: Vec<_> = items.iter().map(|i| i.id).collect();
    let of = |wanted: &[&str]| -> Vec<Uuid> {
        items
            .iter()
            .filter(|i| wanted.contains(&i.kind.as_str()))
            .map(|i| i.id)
            .collect()
    };
    let parents = of(&["artist", "album"]);
    let episodes = if pictures {
        Vec::new()
    } else {
        of(&["episode"])
    };
    let tracks = of(&["track"]);
    let shows = if pictures {
        Vec::new()
    } else {
        of(&["tv", "anime", "season"])
    };
    let titles: Vec<_> = items
        .iter()
        .filter(|i| !pictures && matches!(i.kind.as_str(), "track" | "album" | "artist"))
        .filter(|i| crate::metadata::other_names::is_foreign(&i.title))
        .map(|i| (i.id, i.title.clone()))
        .collect();
    let names = crate::metadata::other_names::known_as(pool, titles);
    // What needs only the IDs is read beside the reads that fill in the items
    // one after another.
    let filled = async {
        if !pictures {
            super::progress::decorate(pool, user, items).await?;
            super::reading::decorate(pool, user, items, selection).await?;
        }
        let mut index: HashMap<_, _> = items.iter_mut().map(|i| (i.id, i)).collect();
        if !pictures {
            catalog_fields(pool, &mut index).await?;
        }
        let downloaded = catalog_details(pool, &mut index).await?;
        book_credits(pool, &mut index).await?;
        music_creators(pool, &mut index).await?;
        Ok::<_, sqlx::Error>((index, downloaded))
    };
    let counts = async {
        if parents.is_empty() {
            return Ok(Vec::new());
        }
        super::browse::fold_plays(pool, user).await?;
        sqlx::query_as::<_, (Uuid, i64, Option<chrono::DateTime<chrono::Utc>>)>(include_str!(
            "music_counts_asked.sql"
        ))
        .bind(user)
        .bind(&parents)
        .fetch_all(pool)
        .await
    };
    let numbers = async {
        if episodes.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as::<_, (Uuid, i32)>(
            "SELECT id,absolute_number FROM entity_specs
             WHERE kind='episode' AND id=ANY($1) AND absolute_number IS NOT NULL",
        )
        .bind(&episodes)
        .fetch_all(pool)
        .await
    };
    let lyrics = async {
        if tracks.is_empty() {
            return Ok(Vec::new());
        }
        super::lyrics::available(pool, &tracks).await
    };
    let pictured = async {
        let sources = display_sources(pool, &ids).await?;
        let (art, identities) = local_artwork(pool, &sources).await?;
        Ok::<_, sqlx::Error>((sources, art, identities))
    };
    let watched = super::progress::shows(pool, user, &shows);
    let (
        (mut index, downloaded),
        watched,
        counts,
        numbers,
        lyrics,
        names,
        (sources, art, identities),
    ) = tokio::try_join!(filled, watched, counts, numbers, lyrics, names, pictured)?;
    for summary in watched {
        if let Some(row) = index.get_mut(&summary.show()) {
            summary.fill(row);
        }
    }
    for (id, name) in names {
        if let Some(row) = index.get_mut(&id) {
            row.display.known_as = Some(name);
        }
    }
    for row in index.values_mut() {
        if matches!(row.kind.as_str(), "artist" | "album") {
            row.play_count = Some(0);
        }
    }
    for (id, count, last) in counts {
        if let Some(row) = index.get_mut(&id) {
            row.play_count = Some(count);
            row.last_played_at = last;
        }
    }
    for (id, number) in numbers {
        if let Some(row) = index.get_mut(&id) {
            row.absolute_number = Some(number);
        }
    }
    for id in lyrics {
        if let Some(track) = index.get_mut(&id) {
            track.display.has_lyrics = true;
        }
    }
    let (mut whole, mut cards) = (BTreeSet::new(), BTreeSet::new());
    for src in &sources {
        let Some(item) = index.get(&src.item_id) else {
            continue;
        };
        let video = matches!(src.kind.as_str(), "movie" | "episode" | "music_video");
        let listed = video || (flat && src.kind == "audiobook");
        if !listed && !matches!(src.kind.as_str(), "track" | "album" | "book") {
            continue;
        }
        // Music cards use only the embedded stream to rank files. They never
        // expose chapters, companions or the rest of the inspection.
        if matches!(src.kind.as_str(), "track" | "album") {
            if src.available && wanted.wanted(item) {
                cards.insert(src.id);
            }
        } else if video && matches!(wanted, Facts::All) {
            cards.insert(src.id);
        } else if wanted.wanted(item) {
            whole.insert(src.id);
        } else if listed && !pictures {
            cards.insert(src.id);
        }
    }
    let (facts, cards) = tokio::try_join!(
        async { load_facts(pool, &whole.iter().copied().collect::<Vec<_>>()).await },
        async {
            card_facts(
                pool,
                &cards.difference(&whole).copied().collect::<Vec<_>>(),
                matches!(wanted, Facts::All),
            )
            .await
        },
    )?;
    let mut best_audio = HashMap::<Uuid, AudioQuality<'_>>::new();
    for mut src in sources {
        if let Some(i) = index.get_mut(&src.item_id) {
            local(i, &src, &art);
            let probe = facts
                .get(&src.id)
                .map(|facts| &facts.probe)
                .or_else(|| cards.get(&src.id))
                .unwrap_or(&Value::Null);
            if src.available && matches!(i.kind.as_str(), "movie" | "episode" | "music_video") {
                video_quality(i, probe);
            }
            if src.available
                && matches!(i.kind.as_str(), "track" | "album")
                && let Some(audio) = AudioQuality::from_probe(src.id, probe)
                && best_audio
                    .get(&i.id)
                    .is_none_or(|best| audio.rank() > best.rank())
            {
                best_audio.insert(i.id, audio);
            }
            if i.kind == "book"
                && !i.display.has_reader()
                && i.display.details["reader_unavailable"].is_null()
            {
                let reason = probe["reader_unavailable"].as_str().or_else(|| {
                    if probe["encrypted"] == true {
                        Some("encrypted")
                    } else if probe.get("error").is_some() {
                        Some("invalid_document")
                    } else {
                        None
                    }
                });
                if let Some(reason) = reason {
                    i.display.details["reader_unavailable"] = json!(reason);
                    i.display.details["document_format"] = probe["format"].clone();
                }
            }
            let extension = src
                .path
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if i.display.poster.is_none()
                && matches!(i.kind.as_str(), "book" | "audiobook" | "album")
                && matches!(
                    extension.as_str(),
                    "flac"
                        | "m4a"
                        | "m4b"
                        | "mp3"
                        | "alac"
                        | "opus"
                        | "ogg"
                        | "oga"
                        | "wav"
                        | "aif"
                        | "aiff"
                        | "cbz"
                        | "epub"
                )
                && src.size_bytes > 4096
            {
                i.display.artwork.entry("cover".into()).or_insert_with(|| {
                    super::artwork::preview_url(i.id, "cover", 480, &src.identity())
                });
            }
            if flat
                && matches!(
                    i.kind.as_str(),
                    "movie" | "episode" | "music_video" | "audiobook" | "book"
                )
                && !(i.kind == "audiobook" && !selection.parents.is_empty())
            {
                // The item that was asked for keeps every field.
                src.probe = probe.clone();
                let card = !wanted.wanted(i);
                i.display.files.push(src.compact(card));
            }
        }
    }
    for (id, slot, url) in downloaded {
        if let Some(item) = index.get_mut(&id) {
            let display = &mut item.display;
            let place = match slot {
                "poster" => &mut display.poster,
                "logo" => &mut display.logo,
                _ => &mut display.backdrop,
            };
            place.get_or_insert(url);
        }
    }
    for (id, best) in best_audio {
        if let Some(item) = index.get_mut(&id) {
            item.display.best_audio = Some(best.file);
            item.display.quality = Some(audio_label(best.codec, best.depth, best.hz, best.bps));
        }
    }
    // The address of an album's cover changes with the judged choice.
    let albums: Vec<Uuid> = index
        .values()
        .filter(|item| item.kind == "album")
        .map(|item| item.id)
        .collect();
    let mut judged: HashMap<Uuid, String> = HashMap::new();
    if !albums.is_empty() {
        judged = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT entity_id,coalesce(url,path) FROM music_cover_choices WHERE entity_id=ANY($1)",
        )
        .bind(&albums)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    }
    for item in index.values_mut() {
        let poster = match item.kind.as_str() {
            "artist" => "portrait",
            "book" | "audiobook" | "album" | "track" => "cover",
            _ => "poster",
        };
        let wide = if item.kind == "episode" {
            "still"
        } else {
            "backdrop"
        };
        let display = &mut item.display;
        for (slot, width, source) in [
            (
                poster,
                if poster == "cover" { 480 } else { 320 },
                display.poster.as_ref(),
            ),
            (
                wide,
                if wide == "still" { 640 } else { 1280 },
                display.backdrop.as_ref(),
            ),
            ("logo", 640, display.logo.as_ref()),
        ] {
            if let Some(key) = source {
                let mut identity = identities.get(key).unwrap_or(key).clone();
                if let Some(choice) = judged.get(&item.id).filter(|_| slot == "cover") {
                    identity = format!("{identity}\n{choice}");
                }
                display.artwork.insert(
                    slot.into(),
                    super::artwork::preview_url(item.id, slot, width, &identity),
                );
            }
        }
        for file in display.own.values_mut() {
            if let Some(identity) = identities.get(file) {
                *file = identity.clone();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_sized_safe_art_and_prefer_text_free_backdrops() {
        let art = json!([
            {"category":"poster","path":"https://example.org/a.jpg","language":"en","likes":300},
            {"category":"poster","source":"tmdb","path":"/../secret","language":"en","likes":20},
            {"category":"poster","source":"tmdb","path":"/fr.jpg","language":"fr","likes":100},
            {"category":"poster","source":"tmdb","path":"/en.jpg","language":"en"},
            {"category":"backdrop","source":"tmdb","path":"/a.jpg","language":"en"},
            {"category":"backdrop","source":"tmdb","path":"/b.jpg"},
            {"category":"logo","source":"tmdb","path":"/movie.svg"}
        ]);
        assert_eq!(
            choose(&art, "poster").unwrap(),
            "https://image.tmdb.org/t/p/w342/en.jpg"
        );
        assert_eq!(
            choose(&art, "backdrop").unwrap(),
            "https://image.tmdb.org/t/p/w1280/b.jpg"
        );
        assert_eq!(
            choose(&art, "logo").unwrap(),
            "https://image.tmdb.org/t/p/w500/movie.png"
        );
        assert_eq!(choose(&art, "still"), None);
    }

    #[test]
    fn use_cover_art_archive_previews_for_albums() {
        let art = json!([{"category":"front","path":"https://coverartarchive.org/release/923ae2c4-5eba-4770-9e03-a394a16d1e28/31562953640.jpg"}]);
        assert_eq!(
            choose(&art, "poster").unwrap(),
            "https://coverartarchive.org/release/923ae2c4-5eba-4770-9e03-a394a16d1e28/front-500"
        );
    }

    #[test]
    fn a_discogs_picture_is_taken_in_full() {
        let image = json!({"source":"discogs","path":"https://i.discogs.com/full.jpg","thumbnail":"https://i.discogs.com/small.jpg"});
        assert_eq!(
            image_url(&image, "poster").as_deref(),
            Some("https://i.discogs.com/full.jpg")
        );
    }

    #[test]
    fn prefer_anilist_original_and_reject_misleading_hosts() {
        let image = json!({"source":"anilist","path":"https://s4.anilist.co/large.jpg","thumbnail":"https://s4.anilist.co/small.jpg"});
        assert_eq!(
            image_url(&image, "poster").unwrap(),
            "https://s4.anilist.co/large.jpg"
        );
        for bad in [
            "http://assets.fanart.tv/a.jpg",
            "https://assets.fanart.tv.example.org/a.jpg",
            "https://example.org@assets.fanart.tv/a.jpg",
        ] {
            assert_eq!(image_url(&json!({"path":bad}), "poster"), None);
        }
    }

    #[test]
    fn a_card_file_names_only_what_is_there() {
        let source = Source {
            item_id: Uuid::nil(),
            id: Uuid::nil(),
            library_path_id: Uuid::nil(),
            kind: "movie".into(),
            position: 0,
            path: "a.mkv".into(),
            size_bytes: 0,
            modified_at: chrono::Utc::now(),
            available: false,
            probe: json!({"streams": [{"codec_type": "video", "codec_name": "hevc", "width": 3840,
                "disposition": {"attached_pic": 0}}]}),
        };
        let card = source.compact(true);
        assert_eq!(
            card["probe"],
            json!({"streams": [{"codec_type": "video", "codec_name": "hevc", "width": 3840}]})
        );
        assert_eq!(
            (&card["available"], &card["size_bytes"], &card["markers"]),
            (&json!(false), &json!(0), &json!([]))
        );
        let whole = source.compact(false);
        assert!(whole["probe"]["streams"][0]["height"].is_null());
        assert_eq!(
            whole["probe"]["streams"][0]["disposition"]["attached_pic"],
            0
        );
    }
}
