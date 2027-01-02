use crate::rights::age_open;
use ::server::http::client::artwork::extra_pictures;
use ::server::{available_source, visible};
mod biography;
mod chapters;
mod concerts;
pub mod music_artist;
pub mod music_files;
pub mod music_people;
mod music_releases;
mod share;
use super::openapi::TICKET_SECURITY;
use super::openapi::{media_types, request_header, response_header};
use axum::body::Bytes;

use super::*;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
pub mod browse;
pub use ::server::http::client::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
};
use axum::Json;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().merge(browse::routes()).merge(artwork::routes()).merge(music_people::routes()).merge(music_files::routes())
        .api_route("/v1/sessions",post_with(login,|op|{
            use super::admin::errors;
            let op=errors::<400>(op,&["invalid_input"]);
            let op=errors::<401>(op,&["invalid_credentials","code_required","two_step_code_wrong"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("login").tag("Sessions").summary("Sign in for 30 days").response::<200,Json<Login>>()
        }))
        .api_route("/v1/sessions/current",get_with(profile,|op|protected(op).id("currentSession").tag("Sessions")
            .summary("Identify the signed-in user and server role").response::<200,Json<Profile>>()))
        .api_route("/v1/sessions/current",delete_with(logout,|op|signed_in(op).id("logout").tag("Sessions")
            .summary("Revoke this session and its file tickets").response::<204,()>()))
        .api_route("/v1/sessions/others",delete_with(sign_out_others,|op|signed_in(op).id("signOutOtherSessions").tag("Sessions")
            .summary("Revoke every other session of this account and their file tickets").response::<200,Json<SignedOut>>()))
        .api_route("/v1/account/password",put_with(change_password,|op|{
            use super::admin::errors;
            let op=errors::<400>(protected(op),&["invalid_input"]);
            let op=errors::<403>(op,&["sign_in_required","wrong_password"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("changeOwnPassword").tag("Sessions")
                .summary("Change your own password and end your other sign-ins").response::<204,()>()
        }))
        .api_route("/v1/account/username",put_with(change_username,|op|{
            use super::admin::errors;
            let op=errors::<403>(protected(op),&["sign_in_required","read_only","wrong_password"]);
            let op=errors::<409>(op,&["username_taken"]);
            let op=errors::<422>(op,&["invalid_username"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("changeOwnUsername").tag("Sessions")
                .summary("Change your own username").response::<204,()>()
        }))
        .api_route("/v1/libraries",get_with(libraries,|op|protected(op).id("libraries").tag("Library")
            .summary("List libraries this user can read").response::<200,Json<Vec<Library>>>()))
        .api_route("/v1/items",get_with(items,|op|protected(op).id("items").tag("Library")
            .summary("Browse roots or children and search accessible items").response::<200,Json<Vec<Item>>>()))
        .api_route("/v1/items/{id}",get_with(detail,|op|protected(op).id("item").tag("Library")
            .summary("Get an item, its metadata and playback sources").response::<200,Json<Detail>>()))
        .api_route("/v1/items/{id}/lyrics",get_with(lyrics::read,|op|protected(op).id("trackLyrics").tag("Playback")
            .summary("Read lyrics for a granted track: its own, else found online")
            .response::<200,Json<Vec<lyrics::LyricLine>>>().response::<409,Json<Problem>>().response::<422,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/sheet",get_with(lyrics::sheet,|op|protected(op).id("songLyrics").tag("Playback")
            .summary("Read the lyrics of a granted track with word times, thanks and what else there is")
            .response::<200,Json<lyrics::Sheet>>().response::<409,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/choice",put_with(lyrics::choose,|op|protected(op).id("chooseSongLyrics").tag("Playback")
            .summary("Choose, hide or shift the lyrics of a track for this account")
            .response::<200,Json<lyrics::Sheet>>().response::<400,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/share",get_with(share::read,|op|protected(op).id("shareLink").tag("Library")
            .summary("Read the public address of music, a film or a part of a series at heya.media")
            .response::<200,Json<share::ShareLink>>().response::<404,Json<Problem>>()))
        .api_route("/v1/items/{id}/waveform",get_with(waveform::read,|op|protected(op).id("trackWaveform").tag("Playback")
            .summary("Read the loudness shape of a granted track; 202 while the server reads it")
            .response::<200,Json<waveform::Waveform>>().response::<202,Json<waveform::Waveform>>().response::<404,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/catalog",get_with(music_artist::read,|op|protected(op).id("musicArtistCatalog").tag("Library")
            .summary("Match an artist's popular songs and releases to the library")
            .response::<200,Json<music_artist::ArtistCatalog>>()))
        .api_route("/v1/music/releases",get_with(music_releases::read,|op|protected(op).id("musicReleases").tag("Library")
            .summary("Read new and coming releases of the artists that this account plays or loves")
            .response::<200,Json<music_releases::MusicReleases>>()))
        .api_route("/v1/music/artists/{id}/members",get_with(music_lookup::members,|op|protected(op).id("musicArtistMembers").tag("Library")
            .summary("Read an artist's band members and groups")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::ArtistBand>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/biography",get_with(biography::read,|op|protected(op).id("musicArtistBiography").tag("Library")
            .summary("Read an artist's biography in one language")
            .description("Ask beside the artist's page when `overview_language` is another language than the reader's. Without a `text` the one of the page stays. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<biography::Biography>>()
            .response::<400,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/concerts",get_with(concerts::read,|op|protected(op).id("musicArtistConcerts").tag("Library")
            .summary("Read an artist's concerts")
            .description("Coming concerts, and what was played at past ones with the library's own songs. Ask only when somebody opens the artist. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<concerts::Concerts>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/facts",get_with(facts::read,|op|protected(op).id("itemFacts").tag("Library")
            .summary("Read what links an item to others")
            .description("Film and series facts include soundtracks, prizes, source works and places. Music facts include credits, labels, studios, song families and memberships. Ask beside the page. A group without entries is left out. Send the request again after `retry_after` seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/people/{id}/facts",get_with(person_facts,|op|protected(op).id("personFacts").tag("Library")
            .summary("Read the prizes of a person")
            .description("With the titles of the library that they were for. It is the answer of `/v1/items/{id}/facts` and works like it.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/news",get_with(concerts::news,|op|protected(op).id("musicArtistNews").tag("Library")
            .summary("Read titles of music papers about an artist")
            .description("Stories of the last 30 days. Ask only when somebody opens the artist.")
            .response::<200,Json<concerts::News>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/videos",get_with(music_lookup::videos,|op|protected(op).id("musicArtistVideos").tag("Library")
            .summary("Read an artist's official videos")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::MusicVideos>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/chapters",get_with(chapters::chapters,|op|protected(op).id("audiobookChapters").tag("Library")
            .summary("Read a page of audiobook chapters and account progress")
            .response::<200,Json<chapters::ChapterPage>>().response::<404,Json<Problem>>()))
        .api_route("/v1/listens",put_with(progress::listens::save,|op|protected(op).id("reportListens").tag("Playback")
            .summary("Report plays of songs, such as ones made without the server").response::<200,Json<progress::listens::ListenResults>>()))
        .api_route("/v1/items/{id}/progress",put_with(progress::save,|op|protected(op).id("progress").tag("Playback")
            .summary("Save the current user's playback or reading position").response::<200,Json<Item>>().response::<204,()>().response::<400,Json<Problem>>()))
        .api_route("/v1/files/{id}/artwork", get_with(files::artwork, |op| {
            protected(op).id("localArtwork").tag("Library")
                .summary("Read an image from a granted library")
                .response_with::<200, Bytes, _>(|r| {
                    media_types(r, &["image/jpeg", "image/png", "image/webp", "image/gif"])
                })
                .response::<409, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }))
        .api_route("/v1/files/{id}/ticket",post_with(files::ticket,|op|protected(op).id("ticket").tag("Playback")
            .summary("Create a URL for a player that cannot set authorization headers").response::<200,Json<files::Ticket>>()))
        .api_route("/v1/files/{id}/ticket",delete_with(files::release,|op|protected(op).id("releaseTicket").tag("Playback")
            .summary("End a file ticket of this sign-in before it expires").response::<204,()>()))
        .api_route("/v1/files/{id}/content", get_with(files::content, |op| {
            request_header(op, "Range", "A single byte range, for example bytes=0-4095.")
                .with(protected)
                .security_requirement(TICKET_SECURITY)
                .id("content").tag("Playback")
                .summary("Stream a local file or a single byte range")
                .description("GET and HEAD support Range. A file ticket takes precedence over a bearer token when both are supplied. The response media type depends on the file.")
                .response_with::<200, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                })
                .response_with::<206, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                        .with(|r| response_header(r, "Content-Range", "The served byte range and full file length."))
                })
                .response::<409, Json<Problem>>()
                .response_with::<416, (), _>(|r| {
                    response_header(r, "Content-Range", "The full file length, in the form bytes */length.")
                        .description("Invalid or unsatisfiable byte range")
                })
                .response::<503, Json<Problem>>()
        }))
}

#[derive(Deserialize, JsonSchema, Default)]
pub struct Filter {
    /// Include all levels and compact playback sources for native catalog browsing.
    flat: Option<bool>,
    library_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    kind: Option<String>,
    /// Music facts: `label:<id>`, `place:<id>`, `person:<id>:<role>` or `covers:owned`.
    fact: Option<String>,
    /// Case-insensitive title and creator search, including children.
    q: Option<String>,
    /// Only unfinished items with saved progress.
    continuing: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

pub async fn items(
    session: Session,
    State(pool): State<PgPool>,
    Query(f): Query<Filter>,
) -> Result<Json<Vec<Item>>, ApiError> {
    let q = f.q.as_deref().unwrap_or("").trim();
    if q.len() > 256 {
        return Err(invalid());
    }
    let fact = f
        .fact
        .as_deref()
        .map(music_fact_filter::Filter::parse)
        .transpose()?
        .unwrap_or_default();
    // A list of one kind by title is picked first and built after: building
    // every song of a large library to keep fifty takes many seconds.
    if f.parent_id.is_none()
        && fact.kind.is_none()
        && q.is_empty()
        && !f.continuing.unwrap_or(false)
        && let Some(kind) = f.kind.as_deref()
    {
        let ids = titled(&pool, session.user, &f, kind).await?;
        let mut rows: Vec<Item> =
            sqlx::query_as(visible!("AND i.id=ANY($2) ORDER BY i.sort_title,i.id"))
                .bind(session.user)
                .bind(ids)
                .fetch_all(&pool)
                .await?;
        display::decorate(&pool, session.user, &mut rows, f.flat.unwrap_or(false)).await?;
        return Ok(Json(rows));
    }
    let sql=visible!("
        AND ($2::uuid IS NULL OR i.library_id=$2)
        AND (CASE WHEN $3::uuid IS NOT NULL THEN i.parent_id=$3
              ELSE i.parent_id IS NULL OR $4<>'' OR $5::text IS NOT NULL OR $6 OR $9 OR $10::text IS NOT NULL END)
        AND ($4='' OR i.search_terms ILIKE $4 ESCAPE '!' OR i.display_title ILIKE $4 ESCAPE '!')
        AND ($5 IS NULL OR CASE WHEN i.kind='series'
            THEN CASE WHEN spec.anime THEN 'anime' ELSE 'tv' END ELSE i.kind END=$5)
        AND ($10::text IS NULL OR i.id IN (
            WITH fact_input(account,kind,id,role) AS (VALUES ($1::uuid,$10::text,$11::uuid,$12::text)) ",
        include_str!("../../../../src/http/client/music_fact_items.sql"),
        "))
        AND (NOT $6 OR ((p.position>0 OR p.reading_progression>0) AND i.kind<>'track'
            AND NOT p.finished AND NOT p.continue_hidden
            AND (i.kind NOT IN ('movie','episode','music_video') OR p.position>=",
            resume_floor!("coalesce(source.duration_ms,i.duration_ms)"),
            ")))
        ORDER BY CASE WHEN $6 THEN p.updated_at END DESC NULLS LAST,
            CASE WHEN $3 IS NOT NULL AND i.kind='album' THEN i.year END DESC NULLS LAST,
            CASE WHEN $3 IS NOT NULL AND spec.kind='track' THEN spec.disc_number END,
            CASE WHEN $3 IS NOT NULL THEN CASE spec.kind
                WHEN 'track' THEN spec.track_number WHEN 'episode' THEN spec.episode_number
                WHEN 'season' THEN spec.season_number END END,
            i.sort_title,i.id LIMIT $7 OFFSET $8");
    let flat = f.flat.unwrap_or(false);
    let pattern = if q.is_empty() {
        String::new()
    } else {
        format!(
            "%{}%",
            q.replace('!', "!!").replace('%', "!%").replace('_', "!_")
        )
    };
    let mut rows: Vec<Item> = sqlx::query_as(sql)
        .bind(session.user)
        .bind(f.library_id)
        .bind(f.parent_id)
        .bind(pattern)
        .bind(f.kind)
        .bind(f.continuing.unwrap_or(false))
        .bind(f.limit.unwrap_or(50).clamp(1, 200))
        .bind(f.offset.unwrap_or_default().max(0))
        .bind(flat)
        .bind(fact.kind)
        .bind(fact.id)
        .bind(fact.role)
        .fetch_all(&pool)
        .await?;
    display::decorate(&pool, session.user, &mut rows, flat).await?;
    Ok(Json(rows))
}

/// The IDs of one page of a kind, by title: each library's own first ones from
/// its title index, then merged.
async fn titled(pool: &PgPool, account: Uuid, f: &Filter, kind: &str) -> sqlx::Result<Vec<Uuid>> {
    let limit = f.limit.unwrap_or(50).clamp(1, 200);
    let offset = f.offset.unwrap_or_default().clamp(0, i64::MAX / 2);
    sqlx::query_scalar(concat!(
        "SELECT x.id FROM libraries lib
         JOIN library_access a ON a.library_id=lib.id AND a.account_id=$1
         CROSS JOIN LATERAL (
            SELECT i.id,i.sort_title FROM entities i
            WHERE i.library_id=lib.id AND i.available
                AND i.kind=CASE WHEN $3 IN ('tv','anime') THEN 'series' ELSE $3 END
                -- A series is asked for as `tv` or `anime`. No join, so that
                -- the rows keep the order of the index.
                AND $3<>'series' AND (i.kind<>'series' OR $3=CASE WHEN
                    (SELECT tv.anime FROM entity_specs tv WHERE tv.kind='series' AND tv.id=i.id)
                    THEN 'anime' ELSE 'tv' END) ",
        age_open!("i", "$1"),
        " ORDER BY i.sort_title,i.id LIMIT $4+$5
         ) x
         WHERE lib.removed_at IS NULL AND ($2::uuid IS NULL OR lib.id=$2)
         ORDER BY x.sort_title,x.id LIMIT $4 OFFSET $5"
    ))
    .bind(account)
    .bind(f.library_id)
    .bind(kind)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Source {
    #[sqlx(skip)]
    markers: Vec<crate::library::markers::Marker>,
    id: Uuid,
    position: i32,
    size_bytes: i64,
    extension: String,
    /// Full format, stream and chapter information, or document inspection results.
    #[sqlx(skip)]
    probe: Option<Value>,
    available: bool,
}
#[derive(Serialize, JsonSchema)]
pub struct Detail {
    item: Item,
    sources: Vec<Source>,
    /// Trailers and other extra videos of a movie, series or season. They are not playback
    /// sources. Play one with `POST /v1/files/{id}/ticket`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    extras: Vec<crate::library::extras::Extra>,
    /// Song credits, release tags and recording identifiers. Only present for tracks.
    #[serde(skip_serializing_if = "Option::is_none")]
    recording: Option<recording::RecordingInfo>,
    /// Album credits and per-track credits and works. Only expanded on music detail pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    music: Option<music_detail::MusicDetail>,
    metadata: Option<Value>,
    local_edits: Value,
}

pub async fn detail(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Detail>, ApiError> {
    let mut item: Item = sqlx::query_as(visible!("AND i.id=$2"))
        .bind(session.user)
        .bind(id)
        .fetch_optional(&pool)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(hidden)?;
    let mut sources: Vec<Source> = if matches!(
        item.kind.as_str(),
        "tv" | "anime" | "season" | "artist" | "album"
    ) {
        Vec::new()
    } else {
        sqlx::query_as(concat!(
            "SELECT f.id,s.part_number AS position,f.size_bytes,
                    coalesce(lower(substring(f.path from '[.]([^/.]+)$')),'') AS extension,",
            available_source!("$3::text"),
            " AS available
             FROM entity_files s JOIN library_files f ON f.id=s.file_id
             JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=$2
             WHERE s.entity_id=$1 AND f.status<>'missing'
             ORDER BY s.part_number,(f.probed_at IS NOT NULL) DESC,f.id",
        ))
        .bind(id)
        .bind(item.library_id)
        .bind(&item.kind)
        .fetch_all(&pool)
        .await
        .map_err(ApiError::unavailable)?
    };
    let source_ids: Vec<_> = sources.iter().map(|source| source.id).collect();
    let mut facts = display::load_facts(&pool, &source_ids).await?;
    for source in &mut sources {
        source.probe = facts.remove(&source.id).map(|facts| facts.probe);
    }
    if matches!(item.kind.as_str(), "episode" | "movie") {
        for src in sources.iter_mut().filter(|s| s.available) {
            if let Some(probe) = &src.probe {
                src.markers = crate::library::markers::for_file(&pool, src.id, probe).await?;
            }
        }
    }
    let document_key = sqlx::query_scalar::<_, String>(
        "SELECT document_key FROM entity_metadata WHERE entity_id=$1 AND document_key IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?;
    let mut metadata = match document_key {
        Some(key) => Some(
            crate::metadata::document(&key)
                .await
                .map_err(ApiError::unavailable)?,
        ),
        None => None,
    };
    let links = metadata
        .as_mut()
        .and_then(Value::as_object_mut)
        .and_then(|edition| edition.remove("display_links"));
    let edits = sqlx::query_as::<_, (String, String)>(
        "SELECT key,value FROM entity_fields WHERE field_type='edit' AND entity_id=$1 ORDER BY key",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let local_edits = Value::Object(
        edits
            .into_iter()
            .map(|(key, value)| {
                let value = if key == "year" {
                    value
                        .parse::<i32>()
                        .map(Value::from)
                        .unwrap_or_else(|_| Value::String(value))
                } else {
                    Value::String(value)
                };
                (key, value)
            })
            .collect(),
    );
    display::decorate(&pool, session.user, std::slice::from_mut(&mut item), false).await?;
    let record = metadata
        .as_ref()
        .and_then(|edition| edition.get("record"))
        .unwrap_or(&Value::Null);
    display::apply(&mut item, record, &local_edits);
    display::extras::add(&mut item, record, &local_edits);
    display::detail_credits(&pool, &mut item).await?;
    if let Some(Value::Object(links)) = links
        && let Some(details) = item.display.details.as_object_mut()
    {
        for (key, value) in links {
            details.entry(key).or_insert(value);
        }
    }
    video_neighbors(&pool, session.user, &mut item).await?;
    if item.kind == "track"
        && let Some(file) = item.display.best_audio
    {
        sources.sort_by_key(|src| src.id != file);
    }
    let recording = (item.kind == "track").then(|| {
        let probe = sources
            .iter()
            .find(|src| src.available)
            .and_then(|src| src.probe.as_ref())
            .unwrap_or(&Value::Null);
        recording::RecordingInfo::new(probe, record)
    });
    let music = music_detail::load(&pool, session.user, id, item.library_id, &item.kind).await?;
    let extras_of = match item.kind.as_str() {
        "movie" => Some((item.id, false, None)),
        "tv" | "anime" => Some((item.id, true, None)),
        "season" => item
            .parent_id
            .zip(item.number)
            .map(|(series, number)| (series, true, Some(number))),
        _ => None,
    };
    let extras = match extras_of {
        Some((owner, series, season)) => {
            let mut extras =
                crate::library::extras::list(&pool, item.library_id, owner, series, season).await?;
            if !extras.is_empty() {
                let ids: Vec<_> = extras.iter().map(|extra| extra.id).collect();
                let mut pictures = extra_pictures(&pool, session.user, owner, &ids).await?;
                for extra in &mut extras {
                    extra.picture = pictures.remove(&extra.id);
                }
            }
            extras
        }
        None => Vec::new(),
    };
    Ok(Json(Detail {
        item,
        sources,
        extras,
        recording,
        music,
        metadata,
        local_edits,
    }))
}

async fn person_facts(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<facts::Facts>, ApiError> {
    let id = people::kept(&pool, id).await?;
    let record = people::record_of(&pool, session.user, id).await?;
    let lookups = people::language(&pool, session.user, id).await?.is_some();
    facts::answer(&session, &pool, record, lookups).await
}
