//! Give the pictures that providers and feeds keep an address of this server.
//!
//! The server writes down what an address stands for when it names it, so a
//! request only picks one of those notes and never says what is downloaded.
//! The notes are small files in `addresses`, one folder for each owner: the
//! item that shows the picture, or the account that was shown it.
use std::{
    fs,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Original, Role, Session, cache, library::Place, preview_url, provider, respond, revision, snap,
    sources::Item,
};
use crate::http::{ApiError, listen};

const FOLDER: &str = "addresses";
/// The owner of the pictures that belong to no item, such as a station's logo
/// or a candidate for a match.
const SHARED: Uuid = Uuid::nil();
const SHARED_PATH: &str = "/v1/pictures/artwork/";
/// A shared note that no answer has named for this long is removed.
const SHARED_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub(super) fn directory() -> PathBuf {
    cache::directory().join(FOLDER)
}

/// A pick is the revision that the server wrote, so it is always a plain name.
fn note(owner: Uuid, pick: &str) -> Option<PathBuf> {
    (pick.len() == 12 && pick.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| directory().join(owner.to_string()).join(pick))
}

/// Write down a picture and return its revision.
fn remember(owner: Uuid, role: Role, source: &str) -> Option<String> {
    let pick = revision(role.name(), source);
    let path = note(owner, &pick)?;
    if let Ok(found) = fs::metadata(&path) {
        // Keep the age of a shared note below the limit of the sweep.
        let old = |at: SystemTime| at.elapsed().is_ok_and(|age| age > SHARED_AGE / 4);
        if owner == SHARED && found.modified().is_ok_and(old) {
            _ = fs::File::options()
                .append(true)
                .open(&path)
                .and_then(|file| file.set_modified(SystemTime::now()));
        }
    } else {
        let folder = path.parent()?;
        fs::create_dir_all(folder)
            .and_then(|()| {
                let mut temp = tempfile::NamedTempFile::new_in(folder)?;
                std::io::Write::write_all(&mut temp, source.as_bytes())?;
                temp.persist(&path)?;
                Ok(())
            })
            .inspect_err(|error| tracing::warn!(%error, "could not note a picture address"))
            .ok()?;
    }
    Some(pick)
}

fn recall(owner: Uuid, role: Role, pick: &str) -> Option<String> {
    let source = fs::read_to_string(note(owner, pick)?).ok()?;
    (revision(role.name(), &source) == pick).then_some(source)
}

/// The address of a provider picture that an item shows, such as a cast photo.
fn of_item(item: Uuid, role: Role, source: &str) -> Option<String> {
    if !provider::reads(source) {
        return None;
    }
    let pick = remember(item, role, source)?;
    let url = preview_url(item, role.name(), role.default_width(), source);
    Some(format!("{url}&pick={pick}"))
}

/// The address of one of the pictures that only the page of an item shows.
pub(in crate::http::client) fn further(item: Uuid, role: &str, source: &str) -> Option<String> {
    let role = [Role::Cutout, Role::Clearart, Role::Banner, Role::Wide]
        .into_iter()
        .find(|known| known.name() == role)?;
    of_item(item, role, source)
}

/// Replace the provider addresses in an item's details with its own.
pub(crate) fn item_pictures(item: Uuid, details: &mut Value) {
    let replace = |row: &mut Value, key: &str, role: Role| {
        let Some(source) = row[key].as_str() else {
            return;
        };
        if source.starts_with("/v1/") {
            return;
        }
        let url = of_item(item, role, source);
        if let Some(row) = row.as_object_mut() {
            match url {
                Some(url) => row.insert(key.to_owned(), url.into()),
                None => row.remove(key),
            };
        }
    };
    for (list, key, role) in [
        ("cast", "photo", Role::Portrait),
        ("crew", "photo", Role::Portrait),
        ("similar", "photo", Role::Portrait),
        ("related", "poster", Role::Poster),
        ("clips", "thumb", Role::Still),
    ] {
        for row in details[list].as_array_mut().into_iter().flatten() {
            replace(row, key, role);
        }
    }
    for group in details["discography"].as_array_mut().into_iter().flatten() {
        for row in group["items"].as_array_mut().into_iter().flatten() {
            replace(row, "cover", Role::Cover);
        }
    }
}

/// The address of the cover of a release that an artist has.
pub(in crate::http::client) fn release_cover(artist: Uuid, source: &str) -> Option<String> {
    if source.starts_with("/v1/") {
        return Some(source.to_owned());
    }
    of_item(artist, Role::Cover, source)
}

/// The address of a credited person's portrait. Its route reads the portrait
/// from the person, so nothing needs to be noted.
pub(crate) fn person_portrait(person: Uuid, source: &str) -> Option<String> {
    let role = Role::Portrait;
    provider::reads(source).then(|| {
        format!(
            "/v1/people/{person}/artwork/portrait?w={}&v={}",
            role.default_width(),
            revision(role.name(), source)
        )
    })
}

/// Give a list of credits, each with its `person`, our own portrait addresses.
pub(in crate::http) fn credit_portraits(credits: &mut Value) {
    for row in credits.as_array_mut().into_iter().flatten() {
        let Some(row) = row.as_object_mut() else {
            continue;
        };
        let url = row
            .get("person")
            .and_then(Value::as_str)
            .and_then(|person| Uuid::parse_str(person).ok())
            .zip(row.get("photo").and_then(Value::as_str))
            .and_then(|(person, source)| person_portrait(person, source));
        match url {
            Some(url) => row.insert("photo".into(), url.into()),
            None => row.remove("photo"),
        };
    }
}

/// Serve a sized portrait. The caller checks access and reads `source` from the
/// person's row.
pub(in crate::http) async fn portrait(
    person: Uuid,
    source: &str,
    query: PictureQuery,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let role = Role::Portrait;
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let bytes = sized(&Place::loose(person), source, role, width)
        .await
        .ok_or_else(missing)?;
    respond(bytes, source, role, query.v.as_deref(), headers)
}

/// The same portrait for a compatible API.
pub(in crate::http) async fn portrait_picture(
    person: Uuid,
    source: &str,
    width: Option<u32>,
    format: super::PictureFormat,
) -> Option<super::Picture> {
    let role = Role::Portrait;
    let width = snap(width.unwrap_or_else(|| role.default_width()));
    let data = sized(&Place::loose(person), source, role, width).await?;
    super::Picture::new(data, format).await
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "artwork_missing")
}

/// The address of a picture that belongs to no item. Only the server calls
/// this, with a source that a provider, a feed or a saved station named.
fn shared(role: Role, source: &str) -> Option<String> {
    if source.starts_with("/v1/") {
        return Some(source.to_owned());
    }
    if !provider::reads(source) && !listen::picture_host(source) {
        return None;
    }
    let pick = remember(SHARED, role, source)?;
    Some(format!(
        "{SHARED_PATH}{}?w={}&v={pick}&pick={pick}",
        role.name(),
        role.default_width()
    ))
}

/// The address of an artwork choice, by its slot.
pub(in crate::http) fn slot_address(slot: &str, source: &str) -> Option<String> {
    let role = match slot {
        "backdrop" => Role::Backdrop,
        "logo" => Role::Logo,
        "still" => Role::Still,
        "cutout" => Role::Cutout,
        "clearart" => Role::Clearart,
        "banner" => Role::Banner,
        "wide" => Role::Wide,
        _ => Role::Poster,
    };
    shared(role, source)
}

/// What one of its own addresses stands for, when a client sends it back.
/// `None` when the text is not such an address.
pub(in crate::http) fn address_source(address: &str) -> Option<Option<String>> {
    let (_, rest) = address.split_once(SHARED_PATH)?;
    let source = || {
        let (role, query) = rest.split_once('?')?;
        let pick = query.split('&').find_map(|p| p.strip_prefix("pick="))?;
        let role = [Role::Poster, Role::Cover, Role::Logo, Role::Still]
            .into_iter()
            .find(|found| found.name() == role)?;
        recall(SHARED, role, pick)
    };
    Some(source())
}

macro_rules! addresses {
    ($($name:ident $text:ident $role:ident),*) => {$(
        /// Write a picture's source as its address of this server.
        pub(in crate::http) fn $name<S: Serializer>(
            source: &Option<String>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            let url = source.as_deref().and_then(|source| shared(Role::$role, source));
            serde::Serialize::serialize(&url, serializer)
        }

        /// The same for a picture that is always there.
        #[allow(dead_code)]
        pub(in crate::http) fn $text<S: Serializer>(
            source: &str,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&shared(Role::$role, source).unwrap_or_default())
        }
    )*};
}
addresses!(
    poster_address poster_text_address Poster,
    cover_address cover_text_address Cover,
    still_address still_text_address Still
);

#[derive(Deserialize, JsonSchema)]
pub(super) struct SharedPath {
    role: Role,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SharedQuery {
    /// Requested width in pixels. The server selects the nearest preview size.
    w: Option<u32>,
    /// Source revision from the answer that named the picture.
    v: Option<String>,
    /// The picture, from the answer that named it.
    pick: String,
}

pub(super) async fn read_shared(
    _: Session,
    State(pool): State<PgPool>,
    Path(SharedPath { role }): Path<SharedPath>,
    Query(query): Query<SharedQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let source = recall(SHARED, role, &query.pick).ok_or_else(missing)?;
    let width = snap(query.w.unwrap_or_else(|| role.default_width()));
    let digest = Sha256::digest(format!("{}\n{source}", role.name()));
    let mut id = [0; 16];
    id.copy_from_slice(&digest[..16]);
    let place = Place::loose(Uuid::from_bytes(id));
    let bytes = if let Some(station) = listen::logo_of(&source) {
        let render = || logo(&pool, station, role, width);
        cache::get_or_render(&place, &source, role, width, render).await
    } else {
        sized(&place, &source, role, width).await
    };
    let bytes = bytes.ok_or_else(missing)?;
    respond(bytes, &source, role, query.v.as_deref(), &headers)
}

/// The listed picture of a radio station, or the icon of its home page.
async fn logo(pool: &PgPool, station: Uuid, role: Role, width: u32) -> Option<Original> {
    let (listed, homepage) = listen::logo_addresses(pool, station).await?;
    if let Some(listed) = listed
        && let Some(data) = listen::picture(&listed).await
        && let Some(picture) = Original::new(data, role, width, false).await
    {
        return Some(picture);
    }
    let data = listen::home_icon(pool, &homepage?).await?;
    Original::new(data, role, width, false).await
}

/// Only resized copies are kept, within the size budget.
async fn sized(place: &Place, source: &str, role: Role, width: u32) -> Option<Bytes> {
    let render = || async {
        if !provider::reads(source) {
            let data = listen::picture(source).await?;
            return Original::new(data, role, width, false).await;
        }
        let original = provider::sized(source, role, width).await?;
        Some(Original {
            copy: false,
            ..original
        })
    };
    cache::get_or_render(place, source, role, width, render).await
}

/// A picture that an item shows. Its sizes are stored in the item's folder, so
/// they leave with the title.
pub(super) async fn read(
    item: &Item,
    id: Uuid,
    role: Role,
    pick: &str,
    width: u32,
) -> Option<(Bytes, String)> {
    let source = recall(id, role, pick)?;
    let place = item.named_place(format!("{} {pick}", role.name()))?;
    let bytes = sized(&place, &source, role, width).await?;
    Some((bytes, source))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct PictureQuery {
    /// Requested width in pixels. The server selects the nearest preview size.
    w: Option<u32>,
    /// Source revision from the answer that named the picture.
    v: Option<String>,
}

/// Remove the notes of items and accounts that no longer exist.
pub(super) async fn sweep(pool: &PgPool) -> anyhow::Result<()> {
    let owners: Vec<Uuid> = tokio::task::spawn_blocking(|| {
        fs::read_dir(directory())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| Uuid::parse_str(entry.file_name().to_str()?).ok())
            .collect()
    })
    .await?;
    tokio::task::spawn_blocking(|| {
        let folder = directory().join(SHARED.to_string());
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|found| found.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > SHARED_AGE));
            if old {
                _ = fs::remove_file(entry.path());
            }
        }
    })
    .await?;
    let owners: Vec<_> = owners.into_iter().filter(|id| *id != SHARED).collect();
    if owners.is_empty() {
        return Ok(());
    }
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM unnest($1::uuid[]) owner(id)
         WHERE NOT EXISTS(SELECT FROM entities e WHERE e.id=owner.id)
           AND NOT EXISTS(SELECT FROM accounts a WHERE a.id=owner.id)",
    )
    .bind(owners)
    .fetch_all(pool)
    .await?;
    tokio::task::spawn_blocking(move || {
        for id in gone {
            _ = fs::remove_dir_all(directory().join(id.to_string()));
        }
    })
    .await?;
    Ok(())
}
