//! Pictures of local extras. An extra has no item, so its picture is a frame of
//! the video, kept in the folder of its movie or series. A picture is made when
//! the item of an extra is first read, two at a time, and only for that item.
//! Someone is looking at the page, so work hours do not hold it.
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
};

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{Original, Role, cache, library, library::Place, preview_url, sources::Item};
use crate::http::{
    files::LocalFile,
    playback::{StillError, still},
};

const WIDTH: u32 = 480;
/// A file that gave no picture this often is left alone until it changes.
const ATTEMPTS: u32 = 3;
/// Pictures that wait for a slot. Later reads of the item queue the rest.
const WAITING: usize = 256;
static SLOTS: Semaphore = Semaphore::const_new(2);
static QUEUED: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Default::default);

#[derive(sqlx::FromRow)]
struct File {
    id: Uuid,
    size_bytes: i64,
    modified_at: DateTime<Utc>,
    #[sqlx(flatten)]
    file: LocalFile,
}

impl File {
    fn identity(&self) -> String {
        let version = self.modified_at.timestamp_nanos_opt().unwrap_or_default();
        format!("file:{}:{}:{version}", self.id, self.size_bytes)
    }

    fn place(&self, item: &Item) -> Option<Place> {
        item.named_place(format!("extra {}", self.id.simple()))
    }
}

async fn files(pool: &PgPool, item: &Item, ids: &[Uuid]) -> sqlx::Result<Vec<File>> {
    sqlx::query_as(
        "SELECT id,size_bytes,modified_at,library_path_id,path,content_stamp AS stamp,container
         FROM library_files WHERE id=ANY($1) AND library_id=$2 AND class='extra' AND status='ok'",
    )
    .bind(ids)
    .bind(item.library_id())
    .fetch_all(pool)
    .await
}

/// The picture address of each extra that has one. The others are made in the
/// background. The caller must take `ids` from the extras of `owner`.
pub(in crate::http) async fn extra_pictures(
    pool: &PgPool,
    user: Uuid,
    owner: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, String>> {
    let mut pictures = HashMap::new();
    let Some(item) = Item::get(pool, owner, user).await? else {
        return Ok(pictures);
    };
    let wanted: Vec<_> = files(pool, &item, ids)
        .await?
        .into_iter()
        .filter_map(|file| Some((file.place(&item)?, file)))
        .collect();
    let looked = tokio::task::spawn_blocking(move || {
        wanted
            .into_iter()
            .map(|(place, file)| {
                let identity = file.identity();
                let ready = library::has_original(&place, &identity);
                let failed = !ready && library::failures(&place, &identity) >= ATTEMPTS;
                (place, file, identity, ready, failed)
            })
            .collect::<Vec<_>>()
    })
    .await;
    for (place, file, identity, ready, failed) in looked.unwrap_or_default() {
        if ready {
            let url = preview_url(owner, Role::Still.name(), WIDTH, &identity);
            pictures.insert(file.id, format!("{url}&extra={}", file.id));
        } else if !failed {
            queue(pool, place, file);
        }
    }
    Ok(pictures)
}

fn queue(pool: &PgPool, place: Place, file: File) {
    let id = file.id;
    {
        let mut queued = QUEUED.lock().unwrap_or_else(|e| e.into_inner());
        if queued.len() >= WAITING || !queued.insert(id) {
            return;
        }
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        picture(&pool, &place, &file, WIDTH).await;
        QUEUED.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    });
}

/// The sized picture from the artwork cache, made from the video when the
/// cache has none. The cache holds a failure back for ten minutes.
async fn picture(pool: &PgPool, place: &Place, file: &File, width: u32) -> Option<Bytes> {
    let identity = file.identity();
    let render = || async {
        let _slot = SLOTS.acquire().await.ok()?;
        match still(pool, file.id, &file.file).await {
            Ok(frame) => Original::new(frame, Role::Still, width, true).await,
            Err(StillError::Unavailable) => None,
            Err(StillError::Failed) => {
                let (place, identity) = (place.clone(), identity.clone());
                _ = tokio::task::spawn_blocking(move || library::record_failure(&place, &identity))
                    .await;
                None
            }
        }
    };
    cache::get_or_render(place, &identity, Role::Still, width, render).await
}

/// The picture of one extra of `item`, and its source identity. `belongs`
/// runs only when the picture still has to be made, so that no request can
/// fill the folder of another item.
pub(super) async fn read(
    pool: &PgPool,
    item: &Item,
    extra: Uuid,
    width: u32,
    belongs: impl Future<Output = sqlx::Result<bool>>,
) -> sqlx::Result<Option<(Bytes, String)>> {
    let Some(file) = files(pool, item, &[extra]).await?.pop() else {
        return Ok(None);
    };
    let Some(place) = file.place(item) else {
        return Ok(None);
    };
    let identity = file.identity();
    let lookup = (place.clone(), identity.clone());
    let ready = tokio::task::spawn_blocking(move || library::has_original(&lookup.0, &lookup.1))
        .await
        .unwrap_or(false);
    if !ready && !belongs.await? {
        return Ok(None);
    }
    Ok(picture(pool, &place, &file, width)
        .await
        .map(|bytes| (bytes, identity)))
}
