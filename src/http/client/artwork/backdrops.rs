//! Every backdrop of an item: the files beside the media, then the pictures
//! that its saved record lists. A request names one by its revision, so no
//! address from a client is ever fetched.
use std::collections::HashSet;

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::super::{Session, display, hidden, protected};
use super::{
    Original, Role, cache, choice, preview_url, provider, revision,
    sources::{Item, Source},
    upload,
};
use crate::http::{ApiError, Problem};

const LIMIT: usize = 24;
const ROLE: Role = Role::Backdrop;

enum Backdrop {
    File(Source),
    Upload(String),
    Provider(String, Option<display::extras::Credit>),
}

impl Backdrop {
    fn identity(&self) -> String {
        match self {
            Self::File(source) => source.identity(),
            Self::Provider(url, _) | Self::Upload(url) => url.clone(),
        }
    }

    /// The text that a choice keeps for it.
    fn value(&self) -> String {
        match self {
            Self::File(source) => choice::value(source),
            Self::Provider(value, _) | Self::Upload(value) => value.clone(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct ItemPath {
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct Backdrops {
    /// Preview paths, the preferred picture first. At most 24.
    pictures: Vec<String>,
    /// Who to name beside each picture, in the same order. Null: nobody.
    sources: Vec<Option<display::extras::Credit>>,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/items/{id}/backdrops",
        get_with(backdrops, |op| {
            protected(op)
                .id("itemBackdrops")
                .tag("Library")
                .summary("List the backdrops of an item from a granted library")
                .response::<200, Json<Backdrops>>()
                .response::<400, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }),
    )
}

async fn list(pool: &PgPool, item: &Item, id: Uuid) -> Result<Vec<Backdrop>, ApiError> {
    let mut found: Vec<_> = item
        .local_sources(pool, id, ROLE)
        .await?
        .into_iter()
        .map(Backdrop::File)
        .collect();
    let mut conn = pool.acquire().await?;
    let record = crate::metadata::record(&mut conn, id)
        .await
        .map_err(ApiError::unavailable)?;
    drop(conn);
    // Banners are too flat to fill a window, and a picture with a language has text on it.
    let mut images: Vec<_> = record["artwork"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|image| {
            image["category"] != "banner"
                && matches!(
                    image["language"].as_str().unwrap_or_default(),
                    "" | "00" | "und"
                )
        })
        .collect();
    images.sort_by_key(|image| {
        let likes = image["likes"].as_u64().unwrap_or(0);
        (image["source"] == "audiodb", std::cmp::Reverse(likes))
    });
    found.extend(images.into_iter().filter_map(|image| {
        display::choose(&Value::Array(vec![image.clone()]), ROLE.name()).map(|url| {
            let credit = display::extras::credit(&url, &record);
            Backdrop::Provider(url, credit)
        })
    }));
    if let Some((main, true)) = item.provider(ROLE) {
        found = chosen(found, main, item.chosen_backdrops());
    }
    let mut seen = HashSet::new();
    found.retain(|backdrop| seen.insert(backdrop.identity()));
    found.truncate(LIMIT);
    Ok(found)
}

/// What somebody chose comes first. When they chose several, only those stay.
fn chosen(found: Vec<Backdrop>, main: String, several: Vec<String>) -> Vec<Backdrop> {
    let mut rest: Vec<_> = found.into_iter().map(Some).collect();
    let mut take = |wanted: &str| {
        let fits = |one: &&mut Option<Backdrop>| one.as_ref().is_some_and(|b| b.value() == wanted);
        rest.iter_mut().find(fits).and_then(Option::take)
    };
    let mut first: Vec<_> = if main.starts_with("upload:") {
        vec![Backdrop::Upload(main)]
    } else {
        take(&main).into_iter().collect()
    };
    first.extend(several.iter().filter_map(|one| take(one)));
    if several.is_empty() || first.is_empty() {
        first.extend(rest.into_iter().flatten());
    }
    first
}

async fn backdrops(
    session: Session,
    State(pool): State<PgPool>,
    Path(ItemPath { id }): Path<ItemPath>,
) -> Result<Json<Backdrops>, ApiError> {
    let item = Item::get(&pool, id, session.user)
        .await?
        .ok_or_else(hidden)?;
    let found = list(&pool, &item, id).await?;
    let pictures = found
        .iter()
        .map(|backdrop| {
            let identity = backdrop.identity();
            let pick = revision(ROLE.name(), &identity);
            let url = preview_url(id, ROLE.name(), ROLE.default_width(), &identity);
            format!("{url}&pick={pick}")
        })
        .collect();
    let sources = found
        .into_iter()
        .map(|backdrop| match backdrop {
            Backdrop::File(_) | Backdrop::Upload(_) => None,
            Backdrop::Provider(_, credit) => credit,
        })
        .collect();
    Ok(Json(Backdrops { pictures, sources }))
}

/// One listed backdrop. Only its resized previews are kept.
pub(super) async fn read(
    pool: &PgPool,
    item: &Item,
    id: Uuid,
    pick: &str,
    width: u32,
) -> Result<Option<(Bytes, String)>, ApiError> {
    let Some(backdrop) = list(pool, item, id)
        .await?
        .into_iter()
        .find(|backdrop| revision(ROLE.name(), &backdrop.identity()) == pick)
    else {
        return Ok(None);
    };
    // The place takes the listed revision, not the text of the request.
    let identity = backdrop.identity();
    let name = format!("backdrop {}", revision(ROLE.name(), &identity));
    let Some(place) = item.named_place(name) else {
        return Ok(None);
    };
    let render = || async {
        let original = match &backdrop {
            Backdrop::File(source) => source.original(pool, ROLE, width).await?,
            Backdrop::Provider(url, _) => provider::original(url, ROLE, width).await?,
            Backdrop::Upload(value) => {
                Original::new(upload::read(value).await?, ROLE, width, false).await?
            }
        };
        Some(Original {
            copy: false,
            ..original
        })
    };
    let bytes = cache::get_or_render(&place, &identity, ROLE, width, render).await;
    Ok(bytes.map(|bytes| (bytes, identity)))
}
