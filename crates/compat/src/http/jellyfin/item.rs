//! Titles in the form that the apps read.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal, id, time},
    media::{self, MediaSource, MediaStream},
    music::{self, Music},
    server,
    session::Caller,
    trickplay,
};
use crate::{http::client, rights::age_open};

const TICKS_PER_MS: i64 = 10_000;

/// Which of the larger parts an answer has.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Parts {
    Card,
    /// With the files, which apps ask for by name.
    Files,
    /// One title with everything.
    All,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Named {
    pub name: String,
    pub id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Person {
    name: String,
    id: String,
    role: Option<String>,
    #[serde(rename = "Type")]
    kind: &'static str,
    primary_image_tag: Option<String>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct UserData {
    pub played_percentage: Option<f64>,
    unplayed_item_count: Option<i64>,
    pub playback_position_ticks: i64,
    pub play_count: i32,
    pub is_favorite: bool,
    pub last_played_date: Option<String>,
    pub played: bool,
    key: String,
    item_id: String,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Item {
    pub name: String,
    pub server_id: String,
    pub id: String,
    #[serde(rename = "Type")]
    pub kind: &'static str,
    pub media_type: &'static str,
    pub is_folder: bool,
    pub parent_id: Option<String>,
    pub collection_type: Option<&'static str>,
    pub location_type: &'static str,
    pub user_data: UserData,
    pub image_tags: BTreeMap<&'static str, String>,
    pub backdrop_image_tags: Vec<String>,
    pub image_blur_hashes: BTreeMap<String, String>,
    /// Changes with the title. Apps read a title again when it does.
    pub etag: Option<String>,
    pub date_created: Option<String>,
    pub sort_name: Option<String>,
    pub premiere_date: Option<String>,
    pub production_year: Option<i32>,
    pub official_rating: Option<String>,
    pub community_rating: Option<f32>,
    pub critic_rating: Option<f32>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub genre_items: Vec<Named>,
    pub provider_ids: BTreeMap<&'static str, String>,
    pub run_time_ticks: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub series_name: Option<String>,
    pub series_id: Option<String>,
    pub season_name: Option<String>,
    pub season_id: Option<String>,
    pub child_count: Option<i64>,
    pub recursive_item_count: Option<i64>,
    pub status: Option<&'static str>,
    pub air_days: Option<[(); 0]>,
    pub path: Option<String>,
    pub container: Option<String>,
    pub video_type: Option<&'static str>,
    pub has_subtitles: Option<bool>,
    /// Only for a title with several versions.
    pub media_source_count: Option<usize>,
    pub media_sources: Option<Vec<MediaSource>>,
    /// The download right of the account. Infuse plays a title only with it.
    pub can_download: Option<bool>,
    /// The sheets of small pictures over the seek bar, when an app asks.
    pub trickplay: Option<trickplay::Map>,
    /// The place in a playlist, by which an app moves or removes it.
    pub playlist_item_id: Option<String>,
    #[serde(flatten)]
    pub music: Option<Music>,
    #[serde(flatten)]
    pub more: Option<More>,
}

/// What only the answer for one title has.
#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct More {
    can_delete: bool,
    play_access: &'static str,
    enable_media_source_display: bool,
    display_preferences_id: String,
    people: Vec<Person>,
    studios: Vec<Named>,
    taglines: Vec<String>,
    tags: [(); 0],
    production_locations: Vec<String>,
    external_urls: [(); 0],
    remote_trailers: [(); 0],
    local_trailer_count: u8,
    special_feature_count: u8,
    chapters: [(); 0],
    locked_fields: [(); 0],
    lock_data: bool,
    primary_image_aspect_ratio: Option<f64>,
    original_title: Option<String>,
    media_streams: Option<Vec<MediaStream>>,
    width: Option<i64>,
    height: Option<i64>,
    #[serde(rename = "IsHD")]
    is_hd: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Page<T> {
    pub items: Vec<T>,
    pub total_record_count: i64,
    pub start_index: i64,
}

/// Values that are not known are left out, as the apps expect.
pub(super) fn json(answer: &impl Serialize) -> Answer<Json<Value>> {
    fn clean(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|_, value| !value.is_null());
                fields.values_mut().for_each(clean);
            }
            Value::Array(items) => items.iter_mut().for_each(clean),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(answer).map_err(|error| {
        tracing::error!(target: "heya::http::jellyfin::item", %error, "could not write a Jellyfin answer");
        Refusal::Unavailable
    })?;
    clean(&mut value);
    Ok(Json(value))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    parent_id: Option<Uuid>,
    title: String,
    sort_title: String,
    year: Option<i32>,
    release_date: Option<chrono::NaiveDate>,
    duration_ms: Option<i64>,
    audience_rating: Option<f32>,
    critic_rating: Option<f32>,
    added_at: crate::Timestamp,
    changed_at: crate::Timestamp,
    parent_title: Option<String>,
    series_id: Option<Uuid>,
    series_title: Option<String>,
    number: Option<i32>,
    parent_number: Option<i32>,
    status: Option<String>,
    position: i64,
    finished: bool,
    play_count: i32,
    last_played_at: Option<crate::Timestamp>,
    saved: bool,
    seasons: Option<i64>,
    episodes: Option<i64>,
    watched: Option<i64>,
}

const ROWS: &str = concat!(
    "SELECT e.id,e.library_id,e.kind,e.parent_id,e.display_title AS title,e.sort_title,e.year,
        e.release_date,e.duration_ms,e.audience_rating,e.critic_rating,e.added_at,e.changed_at,
        p.display_title AS parent_title,s.id AS series_id,s.display_title AS series_title,
        coalesce(se.season_number,ep.episode_number) AS number,ps.season_number AS parent_number,
        tv.status,CASE WHEN g.position_unit='ms' AND NOT g.finished AND e.kind<>'track'
            THEN g.position ELSE 0 END AS position,
        coalesce(g.finished,false) AS finished,coalesce(g.play_count,0) AS play_count,g.last_played_at,
        EXISTS (SELECT FROM list_items m JOIN lists own ON m.origin='saved' AND own.origin='saved' AND own.id=m.list_id
            WHERE m.entity_id=e.id AND own.account_id=$3 AND own.type='saved') AS saved,
        c.seasons,c.episodes,c.watched
    FROM unnest($1::uuid[]) WITH ORDINALITY o(id,n)
    JOIN entities e ON e.id=o.id AND e.available AND e.library_id=ANY($2)",
    age_open!("e", "$3"),
    "
    LEFT JOIN entities p ON p.id=e.parent_id
    LEFT JOIN entities s ON e.kind='episode' AND s.id=p.parent_id
    LEFT JOIN entity_specs tv ON tv.kind='series' AND tv.id=e.id
    LEFT JOIN entity_specs se ON se.kind='season' AND se.id=e.id
    LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=e.id
    LEFT JOIN entity_specs ps ON ps.kind='season' AND e.kind='episode' AND ps.id=e.parent_id
    LEFT JOIN account_items g ON g.position_unit IS NOT NULL AND g.entity_id=e.id AND g.account_id=$3
    LEFT JOIN LATERAL (
        SELECT count(DISTINCT x.parent_id) AS seasons,count(*) AS episodes,
               count(*) FILTER (WHERE w.finished) AS watched
        FROM entities x LEFT JOIN account_items w ON w.position_unit IS NOT NULL AND w.entity_id=x.id AND w.account_id=$3
        WHERE x.kind='episode' AND x.available AND x.parent_id IN (
            SELECT e.id WHERE e.kind='season'
            UNION ALL SELECT t.id FROM entities t
            WHERE e.kind='series' AND t.parent_id=e.id AND t.kind='season')
    ) c ON e.kind IN ('series','season')
    ORDER BY o.n"
);

/// The names that Jellyfin has for Heya's kinds.
pub(super) fn kind(name: &str) -> Option<&'static str> {
    Some(match name {
        "movie" => "Movie",
        "series" => "Series",
        "season" => "Season",
        "episode" => "Episode",
        "artist" => "MusicArtist",
        "album" => "MusicAlbum",
        "track" => "Audio",
        _ => return None,
    })
}

/// An ID for something that Heya knows by its name only.
pub(super) fn named(space: &str, name: String) -> Named {
    let digest = crate::account::digest(&format!("{space}:{}", name.to_lowercase()));
    Named {
        id: hex::encode(&digest[..16]),
        name,
    }
}

/// The titles with these IDs in the same order. A title that is gone or not
/// open to the account is left out.
pub(super) async fn read(
    pool: &PgPool,
    caller: &Caller,
    ids: &[Uuid],
    parts: Parts,
) -> Answer<Vec<Item>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let account = caller.rights.account;
    let rows = async {
        sqlx::query_as::<_, Row>(ROWS)
            .bind(ids)
            .bind(&caller.rights.libraries)
            .bind(account)
            .fetch_all(pool)
            .await
            .map_err(Refusal::from)
    };
    let details = async {
        sqlx::query_as::<_, (Uuid, String, String)>(
            "SELECT entity_id,key,value FROM entity_fields WHERE field_type='detail' AND entity_id=ANY($1)
             AND key IN ('genre','content_rating','overview','tagline','studio','network','country',
                         'original_title','tmdb','imdb','tvdb') ORDER BY entity_id,key,ordinal",
        )
        .bind(ids)
        .fetch_all(pool)
        .await
        .map_err(Refusal::from)
    };
    let pictures = async {
        client::artwork_of(pool, account, ids)
            .await
            .map_err(Refusal::from)
    };
    let files = async {
        match parts {
            Parts::Card => Ok(HashMap::new()),
            _ => media::sources(pool, caller, ids).await,
        }
    };
    let (rows, details, mut pictures, mut files) =
        tokio::try_join!(rows, details, pictures, files)?;
    let mut known: HashMap<Uuid, HashMap<String, Vec<String>>> = HashMap::new();
    for (id, key, value) in details {
        let values = known.entry(id).or_default().entry(key).or_default();
        if !values.contains(&value) {
            values.push(value);
        }
    }
    let server = server::id()?;
    let codes = address::Pictures::of(caller.session)?;
    let mut items = Vec::with_capacity(rows.len());
    for mut row in rows {
        // A place too early to resume is shown as none.
        if matches!(row.kind.as_str(), "movie" | "episode")
            && row.position < client::resume_floor_ms(row.duration_ms)
        {
            row.position = 0;
        }
        let Some(kind) = kind(&row.kind) else {
            continue;
        };
        let details = known.remove(&row.id).unwrap_or_default();
        let pictures = pictures.remove(&row.id).unwrap_or_default();
        let sources = files.remove(&row.id);
        let mut item = card(row, kind, details, &pictures, &codes, sources, parts);
        item.can_download = (parts != Parts::Card).then(|| {
            caller.rights.permissions.may_download
                && item.media_sources.as_ref().is_some_and(|s| !s.is_empty())
        });
        item.server_id.clone_from(&server);
        items.push(item);
    }
    music::complete(pool, caller, &codes, &mut items).await?;
    if parts == Parts::All {
        for item in &mut items {
            people(pool, &codes, item).await?;
        }
    }
    Ok(items)
}

pub(super) async fn one(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Item> {
    read(pool, caller, &[id], Parts::All)
        .await?
        .pop()
        .ok_or(Refusal::Missing)
}

/// What the account has done with one title.
pub(super) async fn user_data(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Json<Value>> {
    let item = read(pool, caller, &[id], Parts::Card).await?.pop();
    json(&item.ok_or(Refusal::Missing)?.user_data)
}

pub(super) fn ticks(ms: i64) -> i64 {
    ms.saturating_mul(TICKS_PER_MS)
}

/// The tag of a person's portrait.
pub(super) fn portrait_tag(codes: &address::Pictures, person: Uuid, photo: &str) -> Option<String> {
    let address = client::person_portrait(person, photo)?;
    Some(codes.tag(person, revision(&address)?))
}

/// The tag of one of a title's pictures.
pub(super) fn picture_tag(
    codes: &address::Pictures,
    title: Uuid,
    pictures: &BTreeMap<String, String>,
    role: &str,
) -> Option<String> {
    Some(codes.tag(title, revision(pictures.get(role)?)?))
}

/// The revision in one of Heya's picture addresses. It changes with the picture.
fn revision(address: &str) -> Option<&str> {
    address.split_once("&v=")?.1.split('&').next()
}

fn card(
    row: Row,
    kind: &'static str,
    mut details: HashMap<String, Vec<String>>,
    pictures: &BTreeMap<String, String>,
    codes: &address::Pictures,
    sources: Option<Vec<MediaSource>>,
    parts: Parts,
) -> Item {
    let mut take = |key: &str| details.remove(key).unwrap_or_default();
    let mut first = |key: &str| take(key).into_iter().next();
    let provider_ids = [("Tmdb", "tmdb"), ("Imdb", "imdb"), ("Tvdb", "tvdb")]
        .into_iter()
        .filter_map(|(name, key)| Some((name, first(key)?)))
        .collect();
    let (overview, official_rating) = (first("overview"), first("content_rating"));
    let original_title = first("original_title");
    let genres = take("genre");
    let studios = match take("studio") {
        found if found.is_empty() => take("network"),
        found => found,
    };
    let folder = matches!(row.kind.as_str(), "series" | "season" | "artist" | "album");
    let song = kind == "Audio";
    let square = matches!(kind, "MusicArtist" | "MusicAlbum" | "Audio");
    let shown = row.id;
    let tag = |role: &str| picture_tag(codes, shown, pictures, role);
    let mut image_tags = BTreeMap::new();
    for (name, role) in [
        ("Primary", "poster"),
        ("Primary", "still"),
        ("Primary", "cover"),
        ("Primary", "portrait"),
        ("Logo", "logo"),
    ] {
        if let Some(tag) = tag(role) {
            image_tags.entry(name).or_insert(tag);
        }
    }
    let duration = row.duration_ms.filter(|ms| *ms > 0);
    let unwatched = row
        .episodes
        .zip(row.watched)
        .map(|(all, watched)| all - watched);
    let user_data = UserData {
        played_percentage: match (row.episodes, row.watched) {
            (Some(all), Some(watched)) if all > 0 => Some(watched as f64 * 100.0 / all as f64),
            (Some(_), _) => Some(0.0),
            _ => duration
                .filter(|_| row.position > 0)
                .map(|ms| (row.position as f64 * 100.0 / ms as f64).min(100.0)),
        },
        unplayed_item_count: unwatched,
        playback_position_ticks: ticks(row.position),
        // Some apps take a title without plays for one that was not watched.
        play_count: row.play_count.max(row.finished.into()),
        last_played_date: row.last_played_at.map(time),
        played: match unwatched {
            Some(left) => left == 0 && row.episodes != Some(0),
            None => row.finished,
        },
        key: row.id.to_string(),
        item_id: id(row.id),
        is_favorite: row.saved,
    };
    let source = sources.as_ref().and_then(|sources| sources.first());
    let more = (parts == Parts::All).then(|| {
        let picture = source.and_then(MediaSource::size);
        More {
            play_access: "Full",
            enable_media_source_display: true,
            display_preferences_id: id(row.id),
            studios: studios
                .into_iter()
                .map(|name| named("studio", name))
                .collect(),
            taglines: take("tagline"),
            production_locations: take("country"),
            primary_image_aspect_ratio: image_tags.contains_key("Primary").then_some(if square {
                1.0
            } else if row.kind == "episode" {
                16.0 / 9.0
            } else {
                2.0 / 3.0
            }),
            original_title,
            media_streams: source.map(|source| source.media_streams.clone()),
            width: picture.map(|(width, _)| width),
            height: picture.map(|(_, height)| height),
            is_hd: picture.map(|(width, height)| width >= 1280 || height >= 720),
            ..Default::default()
        }
    });
    Item {
        trickplay: (parts == Parts::All).then(Default::default),
        id: id(row.id),
        kind,
        media_type: match (folder, song) {
            (true, _) => "Unknown",
            (_, true) => "Audio",
            _ => "Video",
        },
        is_folder: folder,
        parent_id: Some(id(row.parent_id.unwrap_or(row.library_id))),
        location_type: "FileSystem",
        user_data,
        backdrop_image_tags: tag("backdrop").into_iter().collect(),
        image_tags,
        etag: Some(
            named(
                "version",
                format!("{}:{}", row.id, row.changed_at.timestamp_micros()),
            )
            .id,
        ),
        date_created: Some(time(row.added_at)),
        sort_name: Some(match (kind, row.number) {
            ("Season", Some(number)) => format!("{number:04}"),
            ("Episode", Some(number)) => format!(
                "{:03} - {number:04} - {}",
                row.parent_number.unwrap_or_default(),
                row.title
            ),
            _ => row.sort_title,
        }),
        premiere_date: row
            .release_date
            .map(|day| format!("{day}T00:00:00.0000000Z")),
        production_year: row.year.or_else(|| {
            use chrono::Datelike;
            row.release_date.map(|day| day.year())
        }),
        official_rating,
        // Heya counts to 100, and the apps expect 10 from an audience.
        community_rating: row.audience_rating.map(|rating| rating / 10.0),
        critic_rating: row.critic_rating,
        overview,
        genre_items: genres
            .iter()
            .map(|name| named("genre", name.clone()))
            .collect(),
        genres,
        provider_ids,
        run_time_ticks: duration
            .map(ticks)
            .or_else(|| source.and_then(|source| source.run_time_ticks))
            .filter(|_| !folder),
        index_number: row.number,
        parent_index_number: row.parent_number,
        series_id: match kind {
            "Season" => row.parent_id.map(id),
            _ => row.series_id.map(id),
        },
        series_name: match kind {
            "Season" => row.parent_title.clone(),
            _ => row.series_title,
        },
        season_id: row.parent_id.filter(|_| kind == "Episode").map(id),
        season_name: row.parent_title.filter(|_| kind == "Episode"),
        child_count: row.seasons.map(|seasons| match kind {
            "Season" => row.episodes.unwrap_or_default(),
            _ => seasons,
        }),
        recursive_item_count: row.episodes,
        status: match (kind, row.status.as_deref()) {
            ("Series", Some("Ended" | "Canceled")) => Some("Ended"),
            ("Series", Some(_)) => Some("Continuing"),
            _ => None,
        },
        air_days: (kind == "Series").then_some([]),
        path: source.map(|source| source.path.clone()),
        container: source.and_then(MediaSource::family),
        video_type: (!folder && !song).then_some("VideoFile"),
        has_subtitles: source
            .map(MediaSource::has_subtitles)
            .filter(|subtitles| *subtitles),
        media_source_count: sources.as_ref().map(Vec::len).filter(|count| *count > 1),
        media_sources: sources,
        name: row.title,
        more,
        ..Default::default()
    }
}

type Credit = (
    Uuid,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The first cast and the main crew of one title. An episode has those of its
/// series when it has none.
async fn people(pool: &PgPool, codes: &address::Pictures, item: &mut Item) -> Answer<()> {
    let Some(more) = &mut item.more else {
        return Ok(());
    };
    let own = Uuid::parse_str(&item.id).unwrap_or_default();
    let series = item
        .series_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    for title in [Some(own), series].into_iter().flatten() {
        let found: Vec<Credit> = sqlx::query_as(
            "SELECT p.id,p.name,c.role,c.character,c.job,p.photo FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id
             WHERE c.entity_id=$1 AND (c.role='cast'
                 OR c.job IN ('Director','Writer','Screenplay','Producer','Creator'))
             ORDER BY c.role,c.ordinal,p.id LIMIT 60",
        )
        .bind(title)
        .fetch_all(pool)
        .await?;
        more.people = found
            .into_iter()
            .map(|(person, name, role, character, job, photo)| Person {
                name,
                primary_image_tag: photo.and_then(|photo| portrait_tag(codes, person, &photo)),
                id: id(person),
                kind: match (role.as_str(), job.as_deref()) {
                    ("cast", _) => "Actor",
                    (_, Some("Director")) => "Director",
                    (_, Some("Producer")) => "Producer",
                    (_, Some("Creator")) => "Creator",
                    _ => "Writer",
                },
                role: character.or(job),
            })
            .collect();
        if !more.people.is_empty() {
            break;
        }
    }
    Ok(())
}

/// A person, a view or another thing without files of its own.
pub(super) fn plain(kind: &'static str, id: String, name: String) -> Answer<Item> {
    Ok(Item {
        server_id: server::id()?,
        user_data: UserData {
            key: id.clone(),
            item_id: id.clone(),
            ..Default::default()
        },
        kind,
        media_type: "Unknown",
        location_type: "FileSystem",
        name,
        id,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_tag_is_the_revision_of_its_address() {
        assert_eq!(
            revision("/v1/items/1/artwork/poster?w=320&v=0123456789ab"),
            Some("0123456789ab")
        );
        assert_eq!(revision("/v1/items/1/artwork/poster?w=320"), None);
    }

    #[test]
    fn unknown_values_are_left_out() {
        let item = Item {
            name: "Card".into(),
            ..Default::default()
        };
        let Json(value) = json(&item).unwrap();
        assert_eq!(value["Name"], "Card");
        assert!(value.get("Overview").is_none() && value.get("PlayAccess").is_none());
        assert_eq!(value["Genres"], serde_json::json!([]));
    }

    #[test]
    fn a_name_has_one_id_in_any_case() {
        assert_eq!(
            named("genre", "Drama".into()).id,
            named("genre", "drama".into()).id
        );
        assert_ne!(
            named("genre", "Drama".into()).id,
            named("studio", "Drama".into()).id
        );
    }
}
