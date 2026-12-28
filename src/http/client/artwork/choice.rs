//! What a person can choose for an item beside the pictures of the catalog: the
//! files in its folder. A chosen file is kept as `file:<id>`.
use axum::body::Bytes;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Original, Role, cache, preview_url, revision,
    sources::{Item, Source},
};

/// A picture file beside the media.
pub(in crate::http) struct Beside {
    /// `file:<id>`, as a choice keeps it.
    pub(in crate::http) value: String,
    /// The name of the file, without its folder.
    pub(in crate::http) name: String,
    pub(in crate::http) url: String,
}

pub(super) fn value(source: &Source) -> String {
    format!("file:{}", source.id())
}

fn role(kind: &str, slot: &str) -> Option<Role> {
    Some(match (slot, kind) {
        ("poster", "album" | "track" | "book" | "audiobook") => Role::Cover,
        ("poster", "artist") => Role::Portrait,
        ("poster", _) => Role::Poster,
        ("backdrop", _) => Role::Backdrop,
        ("logo", _) => Role::Logo,
        ("still", _) => Role::Still,
        ("cutout", _) => Role::Cutout,
        ("clearart", _) => Role::Clearart,
        ("banner", _) => Role::Banner,
        ("wide", _) => Role::Wide,
        _ => return None,
    })
}

/// The files that the item would show in this slot, its first choice first.
pub(in crate::http) async fn beside(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    slot: &str,
) -> sqlx::Result<Vec<Beside>> {
    let Some(item) = Item::get(pool, id, account).await? else {
        return Ok(Vec::new());
    };
    let Some(role) = role(&item.kind, slot) else {
        return Ok(Vec::new());
    };
    let files = item.local_sources(pool, id, role).await?;
    Ok(files
        .iter()
        .filter(|source| source.beside())
        .map(|source| {
            let identity = source.identity();
            let url = preview_url(id, role.name(), role.default_width(), &identity);
            Beside {
                value: value(source),
                name: source.name().to_owned(),
                url: format!("{url}&pick={}", revision(role.name(), &identity)),
            }
        })
        .collect())
}

/// One of these files, by the revision that its address names.
pub(super) async fn read(
    pool: &PgPool,
    item: &Item,
    id: Uuid,
    role: Role,
    pick: &str,
    width: u32,
) -> sqlx::Result<Option<(Bytes, String)>> {
    let files = item.local_sources(pool, id, role).await?;
    let Some(source) = files
        .iter()
        .find(|source| revision(role.name(), &source.identity()) == pick)
    else {
        return Ok(None);
    };
    // The place takes the revision of the file, not the text of the request.
    let identity = source.identity();
    let name = format!("{} {}", role.name(), revision(role.name(), &identity));
    let Some(place) = item.named_place(name) else {
        return Ok(None);
    };
    let render = || async {
        let original = source.original(pool, role, width).await?;
        Some(Original {
            copy: false,
            ..original
        })
    };
    let bytes = cache::get_or_render(&place, &identity, role, width, render).await;
    Ok(bytes.map(|bytes| (bytes, identity)))
}
