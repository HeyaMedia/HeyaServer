//! What the compatible APIs read, so that they follow the same rules.

use std::collections::{BTreeMap, HashMap};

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
