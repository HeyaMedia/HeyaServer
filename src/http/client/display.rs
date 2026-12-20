//! Build a display page from the local inventory and matched snapshots.
//! No request to a provider, metadata service, or filesystem during a browse.
use super::Item;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use uuid::Uuid;

#[derive(Default, Serialize, JsonSchema)]
pub(super) struct Display {
    overview: Option<String>,
    original_title: Option<String>,
    release_date: Option<String>,
    runtime_minutes: Option<i64>,
    tagline: Option<String>,
    genres: Vec<String>,
    ratings: Vec<Value>,
    rating: Option<f64>,
    poster: Option<String>,
    pub(super) backdrop: Option<String>,
    logo: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    artwork: BTreeMap<String, String>,
    pub(super) details: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<Value>,
    pages: Option<i64>,
    /// The installed native readers can open this source directly.
    #[serde(skip_serializing_if = "Option::is_none")]
    reader: Option<Reader>,
    release_type: Option<String>,
    /// Highest available source quality. PCM and lossless codecs use bit depth and kHz.
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<String>,
    #[serde(skip)]
    pub(super) best_audio: Option<Uuid>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    has_lyrics: bool,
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

    pub(in crate::http::client) fn has_cover(&self) -> bool {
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
    let raw = if slot == "poster" && image["source"] != "anilist" {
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
        "artworks.thetvdb.com"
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

pub(super) fn choose(images: &Value, slot: &str) -> Option<String> {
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
            category != "entry_poster" && category != "banner",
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

fn apply(item: &mut Item, record: &Value, edits: &Value) {
    let d = &mut item.display;
    let info = &record["detail"]["data"];
    if let Some(title) = text(&edits["title"]).or_else(|| text(&record["title"])) {
        item.title = title;
    }
    d.overview = text(&edits["overview"])
        .or_else(|| text(&edits["summary"]))
        .or_else(|| text(&record["overview"]));
    d.original_title = text(&record["original_title"]);
    d.tagline = text(&info["tagline"]);
    d.release_date = text(&record["date"]);
    if item.year.is_none() {
        item.year = d
            .release_date
            .as_deref()
            .and_then(|date| date.get(..4)?.parse().ok());
    }
    d.runtime_minutes = info["runtime"]
        .as_i64()
        .or_else(|| info["runtimes"][0].as_i64());
    d.genres = edits["genres"]
        .as_array()
        .or_else(|| record["genres"].as_array())
        .into_iter()
        .flatten()
        .filter_map(text)
        .collect();
    d.release_type =
        text(&info["primary_type"]).filter(|s| matches!(s.as_str(), "Album" | "Single" | "EP"));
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
            if d.rating.is_none() || source == "IMDb" {
                d.rating = Some((10.0 * value / scale).clamp(0.0, 10.0));
            }
            d.ratings
                .push(json!({"source":source,"value":value,"scale":scale,"votes":r["votes"]}));
        }
    }
    let book = matches!(item.kind.as_str(), "book" | "audiobook");
    if !book || !d.details.is_object() {
        d.details = json!({});
    }
    if book && record["detail"]["kind"].as_str() == Some(item.kind.as_str()) {
        for key in ["format", "publisher", "edition", "language", "published", "openlibrary_work"] {
            if let Some(value) = text(&info[key]) {
                d.details[key] = json!(value);
            }
        }
        for key in ["authors", "narrators"] {
            let names: Vec<_> = info[key].as_array().into_iter().flatten().filter_map(text).collect();
            if !names.is_empty() {
                if key == "authors" {
                    item.creator = Some(names.join(", "));
                }
                d.details[key] = json!(names);
            }
        }
        for key in ["isbn", "openlibrary", "asin"] {
            if let Some(value) = text(&record["ids"][key]) {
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
        if !info[from].is_null() {
            d.details[to] = info[from].clone();
        }
    }
    if info["seasons"].is_i64() && info["episodes"].is_i64() {
        d.details["total"] = json!({"seasons":info["seasons"],"episodes":info["episodes"]});
    }
    let art = &record["artwork"];
    d.poster = choose(art, "poster");
    d.backdrop = choose(
        art,
        if item.kind == "episode" {
            "still"
        } else {
            "backdrop"
        },
    );
    d.logo = choose(art, "logo");
}

#[derive(sqlx::FromRow)]
struct Source {
    item_id: Uuid,
    id: Uuid,
    position: i32,
    path: String,
    size_bytes: i64,
    modified_ns: i64,
    available: bool,
    probe: Value,
}
impl Source {
    fn compact(&self) -> Value {
        let streams:Vec<_>=self.probe["streams"].as_array().into_iter().flatten().filter_map(|s|{
            if !matches!(s["codec_type"].as_str(),Some("video"|"audio"|"subtitle")) {return None;}
            Some(json!({"codec_type":s["codec_type"],"codec_name":s["codec_name"],"height":s["height"],
              "channels":s["channels"],"channel_layout":s["channel_layout"],"tags":{"language":s["tags"]["language"],"title":s["tags"]["title"]},
              "disposition":{"attached_pic":s["disposition"]["attached_pic"]}}))
        }).collect();
        let extension = self
            .path
            .rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default();
        json!({"id":self.id,"position":self.position,"extension":extension,"size_bytes":self.size_bytes,
               "available":self.available,"markers":[],"probe":{"format":{"duration":self.probe["format"]["duration"]},"streams":streams}})
    }
}

type Artwork = HashMap<(Uuid, String), Vec<(String, String, String)>>;
fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn local(item: &mut Item, path: &str, art: &Artwork) {
    let directory = folder(path);
    let stem = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .rsplit_once('.')
        .map_or("", |(s, _)| s);
    let series = matches!(item.kind.as_str(), "tv" | "anime" | "season");
    let above = folder(directory);
    let parent = if item.kind == "artist"
        || (series
            && directory.rsplit('/').next().is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.starts_with("season") || s == "specials" || s == "extras"
            })) {
        above
    } else {
        directory
    };
    let d = &mut item.display;
    for (asset, name, url) in art
        .get(&(item.library_id, parent.to_owned()))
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
                if item
                    .number
                    .is_some_and(|n| name.to_lowercase() == format!("season{n:02}-poster")) =>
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
            _ => (),
        }
    }
}

// Keep each label tied to one real stream. Combining the highest rate
// and depth from different files could advertise a format nobody owns.
async fn audio_quality(pool: &PgPool, index: &mut HashMap<Uuid, &mut Item>) -> sqlx::Result<()> {
    let ids: Vec<_> = index
        .values()
        .filter(|i| matches!(i.kind.as_str(), "album" | "track"))
        .map(|i| i.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let best = sqlx::query_as::<_, (Uuid, Uuid, String, Option<i32>, Option<i32>, Option<i32>)>(
        r#"WITH facts AS (
            SELECT s.item_id, f.id, a->>'codec_name' codec,
              CASE WHEN a->>'bits_per_raw_sample' ~ '^[1-9][0-9]?$' THEN (a->>'bits_per_raw_sample')::int
                   WHEN a->>'bits_per_sample' ~ '^[1-9][0-9]?$' THEN (a->>'bits_per_sample')::int END AS depth,
              CASE WHEN a->>'sample_rate' ~ '^[1-9][0-9]{0,6}$' THEN (a->>'sample_rate')::int END AS hz,
              CASE WHEN a->>'bit_rate' ~ '^[1-9][0-9]{0,8}$' THEN (a->>'bit_rate')::int END AS bps
            FROM media_source s JOIN library_file f ON f.id=s.file_id
            CROSS JOIN LATERAL jsonb_path_query_first(f.probe,'$.streams[*] ? (@.codec_type == "audio")') a
            WHERE s.item_id=ANY($1) AND f.class='primary' AND NOT f.retired AND f.missing_since IS NULL
              AND NOT (f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
        )
        SELECT DISTINCT ON (item_id) item_id,id,codec,depth,hz,bps FROM facts WHERE codec IS NOT NULL
        ORDER BY item_id,(codec IN ('flac','alac') OR left(codec,4)='pcm_') DESC,
           depth DESC NULLS LAST, hz DESC NULLS LAST, bps DESC NULLS LAST, id"#)
        .bind(ids).fetch_all(pool).await?;
    for (id, file, codec, depth, hz, bps) in best {
        if let Some(item) = index.get_mut(&id) {
            item.display.best_audio = Some(file);
            item.display.quality = Some(audio_label(
                &codec,
                depth.map(|n| n as u32),
                hz.map(|n| n as u32),
                bps.map(|n| n as u32),
            ));
        }
    }
    Ok(())
}

pub(in crate::http) fn audio_label(
    codec: &str,
    depth: Option<u32>,
    hz: Option<u32>,
    bps: Option<u32>,
) -> String {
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

pub(super) async fn decorate(
    pool: &PgPool,
    user: Uuid,
    items: &mut [Item],
    flat: bool,
) -> sqlx::Result<()> {
    decorate_selection(pool, user, items, flat, &mut Default::default()).await
}

pub(super) async fn decorate_selection(
    pool: &PgPool,
    user: Uuid,
    items: &mut [Item],
    flat: bool,
    selection: &mut super::reading::Selection,
) -> sqlx::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    super::progress::decorate(pool, user, items).await?;
    super::reading::decorate(pool, user, items, selection).await?;
    let ids: Vec<_> = items.iter().map(|i| i.id).collect();
    let libraries: Vec<_> = items.iter().map(|i| i.library_id).collect();
    let mut index: HashMap<_, _> = items.iter_mut().map(|i| (i.id, i)).collect();
    let parents: Vec<_> = index
        .values_mut()
        .filter(|row| matches!(row.kind.as_str(), "artist" | "album"))
        .map(|row| {
            row.play_count = Some(0);
            row.id
        })
        .collect();
    if !parents.is_empty() {
        let rows =
            sqlx::query_as::<_, (Uuid, i64, Option<chrono::DateTime<chrono::Utc>>)>(concat!(
                "WITH viewer AS (SELECT $1::uuid AS account_id), counts AS (",
                include_str!("music_counts.sql"),
                ") SELECT id,plays,last_played_at FROM counts WHERE id=ANY($2)",
            ))
            .bind(user)
            .bind(&parents)
            .fetch_all(pool)
            .await?;
        for (id, count, last) in rows {
            if let Some(row) = index.get_mut(&id) {
                row.play_count = Some(count);
                row.last_played_at = last;
            }
        }
    }
    audio_quality(pool, &mut index).await?;
    let tracks: Vec<_> = index
        .values()
        .filter(|i| i.kind == "track")
        .map(|i| i.id)
        .collect();
    if !tracks.is_empty() {
        for id in super::lyrics::available(pool, &tracks).await? {
            if let Some(track) = index.get_mut(&id) {
                track.display.has_lyrics = true;
            }
        }
    }
    let records = sqlx::query_as::<_, (Uuid, Option<Value>, Value)>(
        "SELECT i.id,(s.edition->'record')-'evidence',m.local_edits
         FROM media_item i JOIN metadata_item m ON m.local_id=i.id::text
         LEFT JOIN metadata_snapshot s USING(entity_id,language)
         WHERE i.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for (id, record, edits) in records {
        if let Some(i) = index.get_mut(&id) {
            apply(i, &record.unwrap_or(Value::Null), &edits);
        }
    }
    let sources=sqlx::query_as::<_,Source>(
        "SELECT DISTINCT ON (s.item_id,CASE WHEN i.kind IN ('tv','anime','artist','album','season') THEN NULL ELSE f.id END)
          s.item_id,f.id,s.position,f.path,f.size_bytes,f.modified_ns,
          coalesce(NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true',false) AS available,
          CASE WHEN $2 AND i.kind IN ('movie','episode','audiobook') THEN coalesce(f.probe,'{}')
               WHEN i.kind='book' THEN jsonb_build_object('format',f.probe->'format',
                   'reason',coalesce(f.probe->>'reader_unavailable',
                     CASE WHEN f.probe->>'encrypted'='true' THEN 'encrypted'
                          WHEN f.probe ? 'error' THEN 'invalid_document' END))
               ELSE '{}' END AS probe
         FROM media_source s JOIN media_item i ON i.id=s.item_id
         JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
         WHERE s.item_id=ANY($1) AND i.kind<>'track' AND NOT f.retired AND f.missing_since IS NULL
         ORDER BY s.item_id, CASE WHEN i.kind IN ('tv','anime','artist','album','season') THEN NULL ELSE f.id END, f.path")
        .bind(&ids).bind(flat).fetch_all(pool).await?;
    let directories: BTreeSet<_> = sources
        .iter()
        .flat_map(|src| {
            let dir = folder(&src.path);
            [dir, folder(dir)]
        })
        .collect();
    let images=sqlx::query_as::<_,(Uuid,Uuid,String,String,i64,i64)>(
        "SELECT library_id,id,path,asset,modified_ns,size_bytes FROM library_file WHERE library_id=ANY($1)
        AND class='artwork' AND NOT retired AND missing_since IS NULL AND asset IN ('poster','backdrop','logo','thumb','season_poster')
        AND regexp_replace(path,'(^|/)[^/]*$','')=ANY($2)
        ORDER BY length(path),path")
        .bind(&libraries).bind(directories.into_iter().collect::<Vec<_>>()).fetch_all(pool).await?;
    let mut art = Artwork::new();
    let mut identities = HashMap::new();
    for (lib, id, path, asset, version, size) in images {
        let url = format!("/v1/files/{id}/artwork?v={version:x}");
        identities.insert(url.clone(), format!("file:{id}:{size}:{version}"));
        let name = path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .rsplit_once('.')
            .map_or("", |(n, _)| n);
        art.entry((lib, folder(&path).to_string()))
            .or_default()
            .push((asset, name.into(), url));
    }
    let mut sources = sources;
    sources.sort_by_key(|s| (s.position, s.id));
    for src in sources {
        if let Some(i) = index.get_mut(&src.item_id) {
            local(i, &src.path, &art);
            if i.kind == "book" && i.display.reader.is_none()
                && i.display.details["reader_unavailable"].is_null()
                && let Some(reason) = text(&src.probe["reason"])
            {
                i.display.details["reader_unavailable"] = json!(reason);
                i.display.details["document_format"] = src.probe["format"].clone();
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
                    super::artwork::preview_url(
                        i.id,
                        "cover",
                        480,
                        &format!("file:{}:{}:{}", src.id, src.size_bytes, src.modified_ns),
                    )
                });
            }
            if flat
                && matches!(i.kind.as_str(), "movie" | "episode" | "audiobook" | "book")
                && !(i.kind == "audiobook" && !selection.parents.is_empty())
            {
                i.display.files.push(src.compact());
            }
        }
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
                let identity = identities.get(key).unwrap_or(key);
                display.artwork.insert(
                    slot.into(),
                    super::artwork::preview_url(item.id, slot, width, identity),
                );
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
}
