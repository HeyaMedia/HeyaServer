use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
pub const CHANNEL: &str = "heya_live_events_v1";

#[derive(Clone, Deserialize, Serialize)]
pub struct CatalogEntity {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub kind: String,
}

pub type Delta = (Option<CatalogEntity>, Option<CatalogEntity>);

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notice {
    Catalog {
        library_id: Uuid,
        changes: Vec<Delta>,
    },
    Reset {
        library_id: Uuid,
    },
    Watch {
        account_id: Uuid,
        id: Uuid,
    },
    /// A reading of a feed found episodes. Each socket asks which its account gets.
    Podcast {
        feed_key: String,
        found_at: DateTime<Utc>,
    },
    /// Loudness or the audible part of a song is now known.
    Measured {
        file_id: Uuid,
        /// Nothing more comes for this file.
        done: bool,
        /// Who asked, as account and item. The listening server fills it in.
        #[serde(default)]
        to: Vec<(Uuid, Uuid)>,
    },
    /// The server hears messages from now on.
    Started,
    Gap,
}

pub async fn notify_measured(pool: &PgPool, file_id: Uuid, done: bool) -> sqlx::Result<()> {
    let notice = Notice::Measured {
        file_id,
        done,
        to: Vec::new(),
    };
    notify(&mut *pool.acquire().await?, &notice).await
}

async fn notify(conn: &mut PgConnection, notice: &Notice) -> sqlx::Result<()> {
    let payload = serde_json::to_string(notice).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    sqlx::query("SELECT pg_notify($1,$2)")
        .bind(CHANNEL)
        .bind(payload)
        .execute(conn)
        .await?;
    Ok(())
}

/// Record committed visible before/after rows in the same transaction as the catalog write.
pub async fn notify_catalog_batch(
    conn: &mut PgConnection,
    library_id: Uuid,
    changes: Vec<(Option<CatalogEntity>, Option<CatalogEntity>)>,
) -> sqlx::Result<()> {
    // Leave room under PostgreSQL's 8000-byte limit even with two complete rows per change.
    if changes.len() > 32
        || changes
            .iter()
            .flat_map(|(before, after)| before.iter().chain(after))
            .any(|item| {
                !matches!(
                    item.kind.as_str(),
                    "movie"
                        | "series"
                        | "season"
                        | "episode"
                        | "artist"
                        | "album"
                        | "track"
                        | "book"
                        | "audiobook"
                )
            })
    {
        return notify_catalog_reset(conn, library_id).await;
    }
    if changes.is_empty() {
        return Ok(());
    }
    notify(
        conn,
        &Notice::Catalog {
            library_id,
            changes,
        },
    )
    .await
}

pub async fn notify_catalog_reset(conn: &mut PgConnection, library_id: Uuid) -> sqlx::Result<()> {
    notify(conn, &Notice::Reset { library_id }).await
}

pub async fn notify_watch(conn: &mut PgConnection, account_id: Uuid, id: Uuid) -> sqlx::Result<()> {
    notify(conn, &Notice::Watch { account_id, id }).await
}

pub async fn notify_podcast(
    conn: &mut PgConnection,
    feed_key: &str,
    found_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let feed_key = feed_key.to_owned();
    notify(conn, &Notice::Podcast { feed_key, found_at }).await
}
