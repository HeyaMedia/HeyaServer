//! What the compatible APIs read, so that they follow the same rules.

use std::collections::{BTreeMap, HashMap};

use axum::http::StatusCode;
use sqlx::PgPool;
use uuid::Uuid;

pub(in crate::http) use super::artwork::{Picture, PictureFormat, picture, portrait_picture};
use super::{Item, Session, display, progress};
use crate::http::ApiError;

impl Session {
    /// The sign-in of an app for the functions behind Heya's own routes. It can
    /// play and mark, and has no power of an administrator or an editor.
    pub(in crate::http) fn of_app(
        mut rights: crate::rights::Rights,
        id: Uuid,
        username: String,
        digest: Vec<u8>,
    ) -> Self {
        rights.admin = false;
        rights.permissions.may_edit_metadata = false;
        rights.permissions.may_see_activity = false;
        Self {
            user: rights.account,
            rights,
            id,
            admin: false,
            username,
            digest,
            api_token: false,
        }
    }

    /// Save how far a player of another API is in a film or an episode. Heya
    /// decides whether that finishes it.
    pub(in crate::http) async fn save_position(
        &self,
        pool: &PgPool,
        item: Uuid,
        file: Option<Uuid>,
        position_ms: i64,
    ) -> Result<(), ApiError> {
        progress::save_position(pool, self, item, file, position_ms).await
    }

    /// Count a whole play of a song that a player of another API reports. The
    /// same ID counts once. The text says why it was refused.
    pub(in crate::http) async fn played(
        &self,
        pool: &PgPool,
        id: Uuid,
        song_and_file: (Uuid, Uuid),
        started_at: crate::Timestamp,
        length_ms: i64,
    ) -> Result<Result<(), &'static str>, ApiError> {
        progress::listens::played(pool, self, id, song_and_file, started_at, length_ms).await
    }

    /// The lines of a song, with the time of each in milliseconds when it is
    /// known. None for a song without lyrics that can be read.
    pub(in crate::http) async fn lyrics(
        &self,
        pool: &PgPool,
        song: Uuid,
    ) -> Result<Vec<(Option<i64>, String)>, ApiError> {
        match super::lyrics::lines(pool, self.user, song).await {
            Ok((_, lines)) => Ok(lines.into_iter().map(|l| (l.at_ms, l.text)).collect()),
            Err(error)
                if matches!(
                    error.status(),
                    StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
                ) =>
            {
                Ok(Vec::new())
            }
            Err(error) => Err(error),
        }
    }

    /// The songs that the rules of a smart playlist of this account pick now.
    pub(in crate::http) async fn smart_songs(
        &self,
        pool: &PgPool,
        list: Uuid,
    ) -> Result<Vec<Uuid>, ApiError> {
        let id = format!("playlist-{list}");
        super::browse::smart_songs(self, pool, &self.rights.libraries, id).await
    }
}

/// The addresses of the pictures of these items, by role.
pub(in crate::http) async fn artwork_of(
    pool: &PgPool,
    account: Uuid,
    ids: &[Uuid],
) -> sqlx::Result<HashMap<Uuid, BTreeMap<String, String>>> {
    let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
        .bind(account)
        .bind(ids)
        .fetch_all(pool)
        .await?;
    display::decorate_selection(
        pool,
        account,
        &mut items,
        false,
        display::Facts::Pictures,
        &mut Default::default(),
    )
    .await?;
    Ok(items
        .into_iter()
        .map(|item| (item.id, item.display.into_artwork()))
        .collect())
}

/// The episode to watch next in each show with progress, and how many there are.
pub(in crate::http) async fn next_episodes(
    pool: &PgPool,
    account: Uuid,
    libraries: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(Vec<Uuid>, i64)> {
    let mut totals = BTreeMap::new();
    let ids = progress::continuing(
        pool,
        account,
        libraries,
        &mut totals,
        &["episode"],
        offset,
        limit,
    )
    .await?;
    Ok((ids, totals.values().sum()))
}
