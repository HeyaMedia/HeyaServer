use super::{
    ApiError, EpisodeFilter, EpisodeOrder, Result, directory::PodcastCategory, feeds, hidden,
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, QueryBuilder};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const PODCAST_LIMIT: i64 = 500;
const IMPORT_INTERVAL: Duration = Duration::from_secs(10);
static IMPORT_SLOT: LazyLock<Mutex<HashMap<Uuid, Instant>>> = LazyLock::new(Default::default);

#[derive(Serialize, JsonSchema)]
pub(super) struct Podcast {
    pub id: Uuid,
    title: String,
    pub feed_url: String,
    publisher: String,
    summary: String,
    /// The show's own page.
    website: Option<String>,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    language: Option<String>,
    /// The categories that the feed names, such as "Society & Culture".
    categories: Vec<String>,
    /// Whether the feed calls itself explicit. Null when it says nothing.
    explicit: Option<bool>,
    /// When the server last read the feed.
    last_checked: Option<DateTime<Utc>>,
    subscribed: bool,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PodcastEpisode")]
pub(super) struct Episode {
    id: Uuid,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
    explicit: Option<bool>,
    /// The episode came after the account began to follow the show, and it is
    /// neither started nor heard.
    new: bool,
    progress: Option<Progress>,
}

#[derive(Clone, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "PodcastProgress")]
pub(super) struct Progress {
    position_ms: i64,
    finished: bool,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PodcastBrowse {
    total: i64,
    subscriptions: Vec<Uuid>,
    in_progress: i64,
    unplayed: i64,
    /// Episodes that came after the account began to follow their show, neither
    /// started nor heard.
    new: i64,
    continuing: Vec<PodcastPreview>,
    latest: Vec<PodcastPreview>,
}

#[derive(Clone, Serialize, JsonSchema)]
struct PodcastPreview {
    podcast_id: Uuid,
    episode: Episode,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastProgressSummary")]
pub(super) struct ProgressSummary {
    #[serde(flatten)]
    podcast: Podcast,
    total_count: i64,
    watched_count: i64,
    started_count: i64,
    unplayed_count: i64,
    new_count: i64,
    primary: Option<String>,
    watch_state: String,
    next: Option<Uuid>,
    next_episode: Option<Episode>,
}

#[derive(sqlx::FromRow)]
pub(super) struct FeedState {
    pub feed_key: String,
    pub feed_url: String,
    subscribed: bool,
}

#[derive(sqlx::FromRow)]
struct PodcastRow {
    feed_key: String,
    feed_url: String,
    title: Option<String>,
    publisher: Option<String>,
    summary: Option<String>,
    website: Option<String>,
    image_url: Option<String>,
    language: Option<String>,
    categories: Option<Vec<String>>,
    explicit: Option<bool>,
    checked_at: Option<DateTime<Utc>>,
    subscribed: bool,
}

impl From<PodcastRow> for Podcast {
    fn from(row: PodcastRow) -> Self {
        Self {
            id: podcast_id(&row.feed_key),
            title: row.title.unwrap_or_else(|| row.feed_url.clone()),
            feed_url: row.feed_url,
            publisher: row.publisher.unwrap_or_default(),
            summary: row.summary.unwrap_or_default(),
            website: row.website,
            image_url: row.image_url,
            language: row.language,
            categories: row.categories.unwrap_or_default(),
            explicit: row.explicit,
            last_checked: row.checked_at,
            subscribed: row.subscribed,
        }
    }
}

/// Keeps a query to the shows that the account's age limit lets through. The
/// account is `$1` and the feed `f`. It starts with `AND`.
macro_rules! show_open {
    () => {
        " AND CASE WHEN f.explicit THEN 2 WHEN f.explicit IS NULL THEN 1 ELSE 0 END
            <=(SELECT podcast_ceiling($1)) "
    };
}
/// The same for an episode `e`, which is explicit when its show is.
const EPISODE_OPEN: &str = " AND CASE WHEN f.explicit OR e.explicit THEN 2
        WHEN coalesce(e.explicit,f.explicit) IS NULL THEN 1 ELSE 0 END
    <=(SELECT podcast_ceiling($1)) ";

macro_rules! podcast_sql {
    ($after:literal) => {
        concat!(
            "SELECT s.feed_key,s.feed_url,f.title,f.publisher,f.summary,f.website,f.image_url,
                    f.language,f.categories,f.explicit,f.checked_at,s.subscribed
             FROM podcast_state s LEFT JOIN podcast_feeds f ON f.feed_key=s.feed_key
             WHERE s.account_id=$1 AND s.episode_key IS NULL ",
            show_open!(),
            $after
        )
    };
}

/// An episode with the account's progress in it.
#[derive(sqlx::FromRow)]
struct EpisodeRow {
    id: Uuid,
    feed_key: String,
    title: String,
    summary: String,
    published_at: Option<DateTime<Utc>>,
    duration_seconds: Option<i32>,
    audio_url: String,
    explicit: Option<bool>,
    is_new: bool,
    position_ms: Option<i64>,
    finished: Option<bool>,
    updated_at: Option<DateTime<Utc>>,
}

impl From<EpisodeRow> for Episode {
    fn from(row: EpisodeRow) -> Self {
        let progress = match (row.position_ms, row.finished, row.updated_at) {
            (Some(position_ms), Some(finished), Some(updated_at)) => Some(Progress {
                position_ms,
                finished,
                updated_at,
            }),
            _ => None,
        };
        Self {
            id: row.id,
            title: row.title,
            summary: row.summary,
            published_at: row.published_at,
            duration_seconds: row.duration_seconds,
            audio_url: row.audio_url,
            explicit: row.explicit,
            new: row.is_new,
            progress,
        }
    }
}

/// Whether an episode `e` came after the account began to follow its show `s`
/// and has no progress `p`.
macro_rules! is_new {
    () => {
        "s.subscribed AND e.found_at>s.followed_at AND p.played IS NOT TRUE
         AND coalesce(p.position_ms,0)=0"
    };
}
// The first bound value is the account, wherever these are used.
const EPISODE: &str = concat!(
    "SELECT e.id,e.feed_key,e.title,e.summary,e.published_at,e.duration_seconds,
     e.audio_url,e.explicit,p.position_ms,p.played AS finished,p.updated_at,coalesce(",
    is_new!(),
    ",false) AS is_new"
);
/// A mark that only holds bookmarks is no progress.
const PROGRESS: &str = " AND (p.position_ms>0 OR p.played OR p.last_played_at IS NOT NULL
    OR p.undo_token IS NOT NULL)";
const STARTED: &str = "p.position_ms>0 AND NOT p.played";
const UNPLAYED: &str = "p.played IS NOT TRUE";
const NEW: &str = is_new!();
const NEWEST: &str = "e.published_at DESC NULLS LAST,e.id";

/// Which episodes a page holds.
#[derive(Default)]
pub(super) struct Wanted {
    pub offset: i64,
    pub limit: i64,
    pub filter: EpisodeFilter,
    pub order: EpisodeOrder,
    pub words: Vec<String>,
}

impl Wanted {
    fn conditions(&self, sql: &mut QueryBuilder<Postgres>) {
        match self.filter {
            EpisodeFilter::All => {}
            EpisodeFilter::Played => {
                sql.push(" AND p.played");
            }
            EpisodeFilter::Unplayed => {
                sql.push(" AND ").push(UNPLAYED);
            }
            EpisodeFilter::InProgress => {
                sql.push(" AND ").push(STARTED);
            }
            EpisodeFilter::New => {
                sql.push(" AND ").push(NEW);
            }
        }
        for word in &self.words {
            let word = word
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            sql.push(" AND e.title||' '||e.summary ILIKE ")
                .push_bind(format!("%{word}%"));
        }
    }

    fn order(&self) -> &'static str {
        match self.order {
            EpisodeOrder::Newest => NEWEST,
            EpisodeOrder::Oldest => "e.published_at NULLS LAST,e.id",
            EpisodeOrder::Recent => "p.updated_at DESC NULLS LAST,e.id",
        }
    }

    fn page(&self, sql: &mut QueryBuilder<Postgres>) {
        sql.push(" ORDER BY ").push(self.order());
        sql.push(" LIMIT ").push_bind(self.limit);
        sql.push(" OFFSET ").push_bind(self.offset);
    }
}

/// The feed of an account's show and what the account played of it.
fn of_show(sql: &mut QueryBuilder<Postgres>, owner: Uuid, key: &str, url: &str) {
    sql.push(
        " FROM podcast_episodes e JOIN podcast_feeds f ON f.feed_key=e.feed_key
        LEFT JOIN podcast_state p ON p.account_id=",
    )
    .push_bind(owner)
    .push(" AND p.feed_url=")
    .push_bind(url.to_owned())
    .push(" AND p.episode_key=e.episode_key")
    .push(PROGRESS)
    .push(
        " LEFT JOIN podcast_state s ON s.account_id=$1 AND s.feed_key=f.feed_key
          AND s.episode_key IS NULL WHERE e.feed_key=",
    )
    .push_bind(key.to_owned())
    .push(EPISODE_OPEN);
}

/// The same for every show that the account follows.
fn of_all(sql: &mut QueryBuilder<Postgres>, owner: Uuid) {
    sql.push(
        " FROM podcast_state s JOIN podcast_feeds f ON f.feed_key=s.feed_key
        JOIN podcast_episodes e ON e.feed_key=s.feed_key
        LEFT JOIN podcast_state p ON p.account_id=s.account_id AND p.feed_url=s.feed_url
            AND p.episode_key=e.episode_key",
    )
    .push(PROGRESS)
    .push(" WHERE s.episode_key IS NULL AND s.subscribed AND s.account_id=")
    .push_bind(owner)
    .push(EPISODE_OPEN);
}

#[derive(Debug, sqlx::FromRow)]
pub(in crate::http) struct EpisodeRef {
    pub feed_key: String,
    pub feed_url: String,
    pub episode_key: String,
}

pub(super) fn feed_key(url: &str) -> String {
    hex::encode(Sha256::digest(url.as_bytes()))
}

// A wire ID is derived from public keys. Authorization always uses the account's feed row.
fn wire_id(domain: &[u8], feed_key: &str, episode_key: &str) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update((feed_key.len() as u64).to_be_bytes());
    hash.update(feed_key.as_bytes());
    hash.update(episode_key.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

pub(in crate::http) fn podcast_id(feed_key: &str) -> Uuid {
    wire_id(b"heya:podcast:", feed_key, "")
}

pub(in crate::http) fn episode_id(feed_key: &str, episode_key: &str) -> Uuid {
    wire_id(b"heya:podcast-episode:", feed_key, episode_key)
}

pub(super) fn full() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "source_limit")
}

pub(super) async fn lock(conn: &mut PgConnection, owner: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM accounts WHERE id=$1 AND NOT disabled FOR UPDATE",
    )
    .bind(owner)
    .fetch_one(conn)
    .await?;
    Ok(())
}

async fn feeds<'e>(db: impl PgExecutor<'e>, owner: Uuid) -> Result<Vec<FeedState>> {
    Ok(sqlx::query_as(concat!(
        "SELECT s.feed_key,s.feed_url,s.subscribed FROM podcast_state s
             LEFT JOIN podcast_feeds f ON f.feed_key=s.feed_key
             WHERE s.account_id=$1 AND s.episode_key IS NULL",
        show_open!()
    ))
    .bind(owner)
    .fetch_all(db)
    .await?)
}

pub(super) async fn owned_feed<'e>(
    db: impl PgExecutor<'e>,
    owner: Uuid,
    id: Uuid,
) -> Result<FeedState> {
    feeds(db, owner)
        .await?
        .into_iter()
        .find(|feed| podcast_id(&feed.feed_key) == id)
        .ok_or_else(hidden)
}

pub(in crate::http) async fn episode_ref(
    conn: &mut PgConnection,
    user: Uuid,
    episode: Uuid,
) -> Result<Option<EpisodeRef>> {
    let known = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT s.feed_key,s.feed_url,e.episode_key FROM podcast_episodes e
         JOIN podcast_feeds f ON f.feed_key=e.feed_key
         JOIN podcast_state s ON s.feed_key=e.feed_key AND s.account_id=$1 AND s.episode_key IS NULL
         WHERE e.id=$2 {EPISODE_OPEN}",
    )))
    .bind(user)
    .bind(episode)
    .fetch_optional(&mut *conn)
    .await?;
    if known.is_some() {
        return Ok(known);
    }
    // A saved bookmark or position may have no such episode in the tables.
    let saved: Vec<EpisodeRef> = sqlx::query_as(concat!(
        "SELECT s.feed_key,p.feed_url,p.episode_key FROM podcast_state p
         JOIN podcast_state s ON s.account_id=p.account_id AND s.feed_url=p.feed_url AND s.episode_key IS NULL
         LEFT JOIN podcast_feeds f ON f.feed_key=s.feed_key
         WHERE p.account_id=$1 AND p.episode_key IS NOT NULL AND NOT EXISTS (
             SELECT FROM podcast_episodes e
             WHERE e.feed_key=s.feed_key AND e.episode_key=p.episode_key)",
        show_open!()
    ))
    .bind(user)
    .fetch_all(conn)
    .await?;
    Ok(saved
        .into_iter()
        .find(|saved| episode_id(&saved.feed_key, &saved.episode_key) == episode))
}

pub(super) async fn podcast_browse(pool: &PgPool, user: Uuid) -> Result<PodcastBrowse> {
    let shows: Vec<(String, bool)> = sqlx::query_as(concat!(
        "SELECT s.feed_key,s.subscribed FROM podcast_state s
         LEFT JOIN podcast_feeds f ON f.feed_key=s.feed_key
         WHERE s.account_id=$1 AND s.episode_key IS NULL",
        show_open!(),
        "ORDER BY lower(coalesce(f.title,s.feed_url)),s.feed_key"
    ))
    .bind(user)
    .fetch_all(pool)
    .await?;
    let wanted = |filter, order, limit| Wanted {
        limit,
        filter,
        order,
        ..Default::default()
    };
    let started = wanted(EpisodeFilter::InProgress, EpisodeOrder::Recent, 12);
    let latest = wanted(EpisodeFilter::Unplayed, EpisodeOrder::Newest, 6);
    let mut new = QueryBuilder::new("SELECT count(*)");
    of_all(&mut new, user);
    new.push(" AND ").push(NEW);
    let ((continuing, in_progress), (latest, unplayed), new) =
        tokio::try_join!(all(pool, user, &started), all(pool, user, &latest), async {
            Ok::<_, ApiError>(new.build_query_scalar::<i64>().fetch_one(pool).await?)
        })?;
    let previews = |found: Vec<EpisodeRow>| -> Vec<PodcastPreview> {
        found
            .into_iter()
            .map(|row| PodcastPreview {
                podcast_id: podcast_id(&row.feed_key),
                episode: row.into(),
            })
            .collect()
    };
    Ok(PodcastBrowse {
        total: shows.len() as i64,
        subscriptions: shows
            .into_iter()
            .filter(|(_, subscribed)| *subscribed)
            .map(|(key, _)| podcast_id(&key))
            .collect(),
        in_progress,
        unplayed,
        new,
        continuing: previews(continuing),
        latest: previews(latest),
    })
}

async fn all(pool: &PgPool, owner: Uuid, wanted: &Wanted) -> Result<(Vec<EpisodeRow>, i64)> {
    let mut count = QueryBuilder::new("SELECT count(*)");
    of_all(&mut count, owner);
    wanted.conditions(&mut count);
    let mut sql = QueryBuilder::new("");
    if wanted.words.is_empty() && !matches!(wanted.order, EpisodeOrder::Recent) {
        // No show can add more to the page than its own first ones, which the
        // index gives in this order.
        sql.push(
            "SELECT e.* FROM podcast_state s JOIN podcast_feeds f ON f.feed_key=s.feed_key
             CROSS JOIN LATERAL (",
        )
        .push(EPISODE)
        .push(
            " FROM podcast_episodes e LEFT JOIN podcast_state p ON p.account_id=s.account_id
              AND p.feed_url=s.feed_url AND p.episode_key=e.episode_key",
        )
        .push(PROGRESS)
        .push(" WHERE e.feed_key=s.feed_key AND s.account_id=")
        .push_bind(owner)
        .push(EPISODE_OPEN);
        wanted.conditions(&mut sql);
        sql.push(" ORDER BY ").push(wanted.order());
        sql.push(" LIMIT ").push_bind(wanted.offset + wanted.limit);
        sql.push(") e WHERE s.episode_key IS NULL AND s.subscribed AND s.account_id=$1");
    } else {
        sql.push(EPISODE);
        of_all(&mut sql, owner);
        wanted.conditions(&mut sql);
    }
    wanted.page(&mut sql);
    let (total, rows) = tokio::try_join!(
        count.build_query_scalar().fetch_one(pool),
        sql.build_query_as().fetch_all(pool),
    )?;
    Ok((rows, total))
}

/// An episode with what a list shows of its podcast.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "PodcastListedEpisode")]
pub(super) struct Listed {
    podcast: Named,
    #[serde(flatten)]
    episode: Episode,
}

#[derive(Clone, Serialize, JsonSchema)]
#[schemars(rename = "PodcastName")]
struct Named {
    id: Uuid,
    title: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
}

/// Episodes of every show that the account follows.
pub(super) async fn listed(
    pool: &PgPool,
    owner: Uuid,
    wanted: &Wanted,
) -> Result<(Vec<Listed>, i64)> {
    let (rows, total) = all(pool, owner, wanted).await?;
    let keys: Vec<_> = rows.iter().map(|row| row.feed_key.as_str()).collect();
    let feeds: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT feed_key,title,image_url FROM podcast_feeds WHERE feed_key=ANY($1)")
            .bind(keys)
            .fetch_all(pool)
            .await?;
    let named: HashMap<_, _> = feeds
        .into_iter()
        .map(|(key, title, image_url)| {
            let id = podcast_id(&key);
            (
                key,
                Named {
                    id,
                    title,
                    image_url,
                },
            )
        })
        .collect();
    let items = rows
        .into_iter()
        .filter_map(|row| {
            Some(Listed {
                podcast: named.get(&row.feed_key)?.clone(),
                episode: row.into(),
            })
        })
        .collect();
    Ok((items, total))
}

/// What one reading of a feed brought to an account that follows the show.
#[derive(Serialize)]
pub(in crate::http) struct Arrival {
    id: Uuid,
    title: String,
    #[serde(serialize_with = "crate::http::cover_address")]
    image_url: Option<String>,
    count: i64,
    /// The newest of them.
    episodes: Vec<ArrivedEpisode>,
}

#[derive(Serialize)]
struct ArrivedEpisode {
    id: Uuid,
    title: String,
}

/// `None` when the account does not follow the show or may not hear them.
pub(in crate::http) async fn arrival(
    conn: &mut PgConnection,
    account: Uuid,
    key: &str,
    found_at: DateTime<Utc>,
) -> sqlx::Result<Option<Arrival>> {
    let rows: Vec<(String, Option<String>, Uuid, String, i64)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT f.title,f.image_url,e.id,e.title,count(*) OVER()
             FROM podcast_state s JOIN podcast_feeds f ON f.feed_key=s.feed_key
             JOIN podcast_episodes e ON e.feed_key=s.feed_key AND e.found_at=$3
             LEFT JOIN podcast_state p ON p.account_id=s.account_id AND p.feed_url=s.feed_url
                 AND p.episode_key=e.episode_key {PROGRESS}
             WHERE s.account_id=$1 AND s.feed_key=$2 AND s.episode_key IS NULL
                 AND {NEW} {EPISODE_OPEN}
             ORDER BY {NEWEST} LIMIT 3"
        )))
        .bind(account)
        .bind(key)
        .bind(found_at)
        .fetch_all(conn)
        .await?;
    let Some((title, image_url, _, _, count)) = rows.first().cloned() else {
        return Ok(None);
    };
    Ok(Some(Arrival {
        id: podcast_id(key),
        title,
        image_url,
        count,
        episodes: rows
            .into_iter()
            .map(|(_, _, id, title, _)| ArrivedEpisode { id, title })
            .collect(),
    }))
}

/// The account's shows, all or those of one category.
pub(super) async fn podcast_page(
    pool: &PgPool,
    owner: Uuid,
    offset: i64,
    size: i64,
    category: Option<PodcastCategory>,
) -> Result<Vec<Podcast>> {
    let rows: Vec<PodcastRow> = sqlx::query_as(podcast_sql!(
        "AND ($4::text IS NULL OR $4=ANY(f.categories))
         ORDER BY s.subscribed DESC,lower(coalesce(f.title,s.feed_url)),s.feed_key LIMIT $2 OFFSET $3"
    ))
    .bind(owner)
    .bind(size)
    .bind(offset)
    .bind(category.map(PodcastCategory::name))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Podcast::from).collect())
}

/// How many shows the account has in each category that a feed names.
pub(super) async fn categories(pool: &PgPool, owner: Uuid) -> Result<HashMap<String, i64>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(concat!(
        "SELECT name,count(*) FROM podcast_state s JOIN podcast_feeds f ON f.feed_key=s.feed_key
         CROSS JOIN LATERAL unnest(f.categories) AS name
         WHERE s.account_id=$1 AND s.episode_key IS NULL",
        show_open!(),
        "GROUP BY name"
    ))
    .bind(owner)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// A feed as a podcast, whether the account has it or not.
pub(super) async fn podcast(pool: &PgPool, owner: Uuid, key: &str) -> Result<Podcast> {
    let row: PodcastRow = sqlx::query_as(concat!(
        "SELECT f.feed_key,f.feed_url,f.title,f.publisher,f.summary,f.website,f.image_url,
                f.language,f.categories,f.explicit,f.checked_at,EXISTS(
                    SELECT FROM podcast_state s WHERE s.account_id=$1 AND s.feed_key=f.feed_key
                      AND s.episode_key IS NULL AND s.subscribed) AS subscribed
         FROM podcast_feeds f WHERE f.feed_key=$2",
        show_open!()
    ))
    .bind(owner)
    .bind(key)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    Ok(row.into())
}

pub(super) async fn existing(pool: &PgPool, owner: Uuid, url: &str) -> Result<Option<Podcast>> {
    let row: Option<PodcastRow> = sqlx::query_as(podcast_sql!("AND s.feed_url=$2"))
        .bind(owner)
        .bind(url)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Podcast::from))
}

/// One of the account's shows after a change.
async fn owned(pool: &PgPool, owner: Uuid, key: &str) -> Result<Podcast> {
    let row: PodcastRow = sqlx::query_as(podcast_sql!("AND s.feed_key=$2"))
        .bind(owner)
        .bind(key)
        .fetch_optional(pool)
        .await?
        .ok_or_else(hidden)?;
    Ok(row.into())
}

pub(super) async fn subscription(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    value: bool,
) -> Result<Podcast> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state = owned_feed(&mut *tx, owner, id).await?;
    if state.subscribed != value {
        sqlx::query(
            "UPDATE podcast_state SET subscribed=$3,updated_at=statement_timestamp(),
                 followed_at=CASE WHEN $3 THEN statement_timestamp() END
             WHERE account_id=$1 AND feed_url=$2 AND episode_key IS NULL",
        )
        .bind(owner)
        .bind(&state.feed_url)
        .bind(value)
        .execute(&mut *tx)
        .await?;
        crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
    }
    tx.commit().await?;
    owned(pool, owner, &state.feed_key).await
}

pub(super) async fn remove_podcast(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state = owned_feed(&mut *tx, owner, id).await?;
    sqlx::query("DELETE FROM podcast_state WHERE account_id=$1 AND feed_url=$2")
        .bind(owner)
        .bind(state.feed_url)
        .execute(&mut *tx)
        .await?;
    crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn refresh_state(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<FeedState> {
    let state = owned_feed(pool, owner, id).await?;
    if feeds::recent(pool, &state.feed_key, Duration::from_secs(60)).await? {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_recently_fetched",
        ));
    }
    Ok(state)
}

pub(super) async fn allow_new_podcast(pool: &PgPool, owner: Uuid) -> Result<()> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    if count >= PODCAST_LIMIT {
        return Err(full());
    }
    Ok(())
}

pub(super) fn consume_import_slot(owner: Uuid) -> Result<()> {
    let now = Instant::now();
    let mut import_slots = IMPORT_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    import_slots.retain(|_, expires| *expires > now);
    if import_slots.contains_key(&owner) || import_slots.len() >= 4096 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "feed_rate_limited",
        ));
    }
    import_slots.insert(owner, now + IMPORT_INTERVAL);
    Ok(())
}

pub(super) async fn save_podcast(
    pool: &PgPool,
    owner: Uuid,
    id: Option<Uuid>,
    url: &str,
    subscribed: Option<bool>,
) -> Result<Podcast> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state: FeedState = if let Some(id) = id {
        let state = owned_feed(&mut *tx, owner, id).await?;
        if state.feed_url != url {
            return Err(hidden());
        }
        state
    } else {
        let (feed_key, feed_url, subscribed, changed): (String, String, bool, bool) = sqlx::query_as(
            "INSERT INTO podcast_state AS p(account_id,feed_key,feed_url,subscribed,followed_at)
             SELECT $1,$2,$3,coalesce($4,true),
                 CASE WHEN coalesce($4,true) THEN statement_timestamp() END
             WHERE (SELECT count(*) FROM podcast_state WHERE account_id=$1 AND episode_key IS NULL)<$5
               OR EXISTS(SELECT FROM podcast_state WHERE account_id=$1 AND feed_url=$3 AND episode_key IS NULL)
             ON CONFLICT(account_id,feed_url,episode_key) DO UPDATE
               SET subscribed=coalesce($4,p.subscribed),updated_at=statement_timestamp(),
                 followed_at=CASE WHEN p.subscribed AND coalesce($4,true) THEN p.followed_at
                     WHEN $4 THEN statement_timestamp() END
             RETURNING feed_key,feed_url,subscribed,OLD.subscribed IS DISTINCT FROM NEW.subscribed",
        ).bind(owner).bind(feed_key(url)).bind(url).bind(subscribed).bind(PODCAST_LIMIT)
         .fetch_optional(&mut *tx).await?.ok_or_else(full)?;
        if changed {
            crate::http::profile::subscriptions_changed(&mut tx, owner).await?;
        }
        FeedState {
            feed_key,
            feed_url,
            subscribed,
        }
    };
    tx.commit().await?;
    owned(pool, owner, &state.feed_key).await
}

/// A page of a feed's episodes, and how many the filter lets through.
pub(super) async fn episode_page(
    pool: &PgPool,
    owner: Uuid,
    key: &str,
    url: &str,
    wanted: &Wanted,
) -> Result<(Vec<Episode>, i64)> {
    let mut count = QueryBuilder::new("SELECT count(*)");
    of_show(&mut count, owner, key, url);
    wanted.conditions(&mut count);
    let mut sql = QueryBuilder::new(EPISODE);
    of_show(&mut sql, owner, key, url);
    wanted.conditions(&mut sql);
    wanted.page(&mut sql);
    let (total, rows) = tokio::try_join!(
        count.build_query_scalar().fetch_one(pool),
        sql.build_query_as::<EpisodeRow>().fetch_all(pool),
    )?;
    Ok((rows.into_iter().map(Episode::from).collect(), total))
}

pub(super) async fn progress(
    pool: &PgPool,
    owner: Uuid,
    show: Uuid,
    episode: Uuid,
    position: i64,
    finished: bool,
) -> Result<Progress> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, owner).await?;
    let state = owned_feed(&mut *tx, owner, show).await?;
    let key = episode_ref(&mut tx, owner, episode)
        .await?
        .filter(|known| known.feed_key == state.feed_key)
        .ok_or_else(hidden)?
        .episode_key;
    let progress = sqlx::query_as(
        "INSERT INTO podcast_state(account_id,feed_key,feed_url,episode_key,position_ms,played,updated_at,last_played_at)
         VALUES ($1,$2,$3,$4,$5,$6,statement_timestamp(),statement_timestamp())
         ON CONFLICT(account_id,feed_url,episode_key) DO UPDATE SET
           position_ms=excluded.position_ms,played=excluded.played,updated_at=excluded.updated_at,
           last_played_at=excluded.last_played_at,undo_token=NULL,undo_expires_at=NULL,undo_total=NULL,
           previous_position_ms=NULL,previous_played=NULL,previous_updated_at=NULL,previous_last_played_at=NULL
         RETURNING position_ms,played AS finished,updated_at",
    ).bind(owner).bind(state.feed_key).bind(state.feed_url).bind(key).bind(position).bind(finished)
     .fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(progress)
}

pub(super) async fn summary(pool: &PgPool, user: Uuid, show: Uuid) -> Result<ProgressSummary> {
    let state = owned_feed(pool, user, show).await?;
    let mut counts = QueryBuilder::new(format!(
        "SELECT count(*),count(*) FILTER (WHERE p.played),count(*) FILTER (WHERE {STARTED}),
             count(*) FILTER (WHERE {NEW})"
    ));
    of_show(&mut counts, user, &state.feed_key, &state.feed_url);
    // The one in progress that was played last, else the newest unplayed.
    let mut next = QueryBuilder::new(EPISODE);
    of_show(&mut next, user, &state.feed_key, &state.feed_url);
    next.push(format!(
        " AND {UNPLAYED} ORDER BY CASE WHEN {STARTED} THEN p.updated_at END DESC NULLS LAST,{NEWEST} LIMIT 1"
    ));
    let ((total_count, watched_count, started_count, new_count), next) = tokio::try_join!(
        counts
            .build_query_as::<(i64, i64, i64, i64)>()
            .fetch_one(pool),
        next.build_query_as::<EpisodeRow>().fetch_optional(pool),
    )?;
    let next_episode = next.map(Episode::from);
    let primary = next_episode.as_ref().map(|e| {
        let started = e
            .progress
            .as_ref()
            .is_some_and(|p| !p.finished && p.position_ms > 0);
        if started { "resume" } else { "play" }.to_owned()
    });
    let watch_state = if total_count > 0 && total_count == watched_count {
        "watched"
    } else if started_count + watched_count > 0 {
        "in_progress"
    } else {
        "unwatched"
    }
    .to_owned();
    Ok(ProgressSummary {
        podcast: owned(pool, user, &state.feed_key).await?,
        total_count,
        watched_count,
        started_count,
        unplayed_count: total_count - watched_count,
        new_count,
        primary,
        watch_state,
        next: next_episode.as_ref().map(|e| e.id),
        next_episode,
    })
}
