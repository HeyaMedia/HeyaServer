//! Give the pictures that providers and feeds keep an address of this server.
//!
//! The server writes down what an address stands for when it names it, so a
//! request only picks one of those notes and never says what is downloaded.
//! The notes are small files in `addresses`, one folder for each owner: the
//! item that shows the picture, or the account that was shown it.
use std::{fs, path::PathBuf};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Original, Role, cache, library::Place, preview_url, provider, respond, revision, snap,
    sources::Item,
};
use crate::http::ApiError;

const FOLDER: &str = "addresses";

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
    if !path.is_file() {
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

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "artwork_missing")
}

/// Only resized copies are kept, within the size budget.
async fn sized(place: &Place, source: &str, role: Role, width: u32) -> Option<Bytes> {
    let render = || async {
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
