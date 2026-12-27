//! Direct catalogue reads are stateless. Library operations persist locally.
mod acoustic;
mod ahead;
mod album_editions;
mod artist_names;
mod artist_releases;
mod barcode;
pub(crate) mod checks;
mod collections;
pub mod copies;
mod credits;
mod display_links;
mod documents;
mod edits;
mod episodes;
mod evidence;
mod genres;
mod hierarchy;
mod items;
mod joint_artists;
mod kept;
mod keywords;
mod listed;
mod music_credits;
mod music_series;
pub(crate) mod other_names;
mod performers;
mod person_join;
mod ratings;
pub(crate) mod sure_album;
pub(crate) use ratings::{
    RATED, RATED_IDS, RATING, SETTING as RATING_COUNTRY, country as rating_country,
};
mod second_try;
mod snapshots;
mod song_version;
mod storefront;
mod sync;
mod viewing_orders;
mod work;
mod writer;
mod wrong_artists;
use crate::cli::json;
pub(crate) use acoustic::{
    FingerprintCandidate, FingerprintMatch, FingerprintSummary,
    candidates as fingerprint_candidates, matches as fingerprint_matches,
    summary as fingerprint_summary,
};
use anyhow::{Context, Result};
pub use artist_releases::run as read_artist_releases;
use clap::{Args, Subcommand};
pub use display_links::display_links;
pub(crate) use documents::{document, gc_documents};
pub(crate) use edits::{EDIT_ORDINAL, apply_edits, record, record_date, restore_edits, set_edit};
pub(crate) use episodes::{ListedEpisode, SeasonList};
pub(crate) use evidence::load_local as local_evidence;
pub(crate) use evidence::{
    everyone, name_key, performer, scope_series_ids, tag_mbid, usable_claim,
};
use heya_metadata_client::{
    Read, Uuid,
    api::{LinkQuery, Search},
};
pub(crate) use hierarchy::parts;
pub(crate) use hierarchy::queue as queue_hierarchy;
pub(crate) use items::enqueue_library;
pub(crate) use items::{
    pin, retry_in, review_candidates, review_client, review_search, same_runtime, select_in,
    start_root,
};
pub(crate) use keywords::fill_keywords;
pub(crate) use snapshots::{Recheck, clear_projection as clear_match, recheck, relanguage};
pub(crate) use storefront::queue as queue_store_tags;
pub use sync::{consume, merged_artists, read_album_series, read_performers};
pub(crate) use writer::{NFO_ORDINAL, PROVIDER_ORDINAL, set_title};

#[derive(Args)]
pub struct Metadata {
    /// Metadata HTTP root. Set HEYA_METADATA_TOKEN separately in the environment.
    #[arg(
        long,
        env = "HEYA_METADATA_URL",
        default_value = "http://127.0.0.1:3071"
    )]
    url: String,
    #[arg(long, default_value = "en-US", global = true)]
    language: String,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Save a lookup locally. Evidence is Discovery JSON or "-" for stdin.
    Enqueue {
        item: String,
        evidence: String,
        /// Explicit optional resources, for example --section musicbrainz,apple.
        #[arg(long = "section", value_delimiter = ',')]
        sections: Vec<String>,
        /// Retired and ignored. A miss always continues at the providers.
        #[arg(long, hide = true)]
        upstream: bool,
        /// Start a fresh request even if the same evidence has already been processed.
        #[arg(long)]
        retry: bool,
    },
    /// Confirm a local ID or private candidate from a selection outcome.
    Select { item: String, choice: Uuid },
    /// Replace the local metadata overrides with a JSON object.
    Edit { item: String, fields: String },
    /// Read a local binding, snapshot and user overrides without network access.
    Cached { item: String },
    /// Queue a conditional read of each matched record in an enabled library.
    Refresh { library: String },
    /// Rebuild items and lookup requests from the last published inventory.
    Reindex { library: String },
    /// Queue parent scopes, or reconcile one matched series now using its published links.
    Backfill {
        /// Use the saved local edition and read season links immediately without rescanning files.
        #[arg(long, conflicts_with_all = ["library", "limit", "retry_errors"])]
        series: Option<Uuid>,
        /// Restrict work to one library with metadata lookups enabled.
        #[arg(long)]
        library: Option<String>,
        /// Maximum number of parent scopes to queue.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
        /// Requeue scopes parked by an error.
        #[arg(long)]
        retry_errors: bool,
    },
    /// Queue display relationships for matched items without contacting metadata.
    QueueDisplayLinks {
        /// Restrict work to one library with metadata lookups enabled.
        #[arg(long, conflicts_with = "item")]
        library: Option<String>,
        /// Queue the matched snapshot of one local item UUID.
        #[arg(long)]
        item: Option<Uuid>,
        /// Maximum number of snapshots to queue.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
        /// Requeue snapshots parked by an error.
        #[arg(long)]
        retry_errors: bool,
    },
    /// Submit due work and poll both feeds now.
    Sync,
    /// Find a saved title, alias or provider ID.
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Read a record by Heya UUID or get the pending lookup receipt.
    Get { id: Uuid },
    /// Inspect provider observations for an entity.
    Sources { id: Uuid },
    /// Read a page of typed links.
    Links {
        id: Uuid,
        #[arg(long)]
        relation: Option<String>,
        #[arg(long)]
        offset: Option<i64>,
    },
    /// Read an artist's grouped discography.
    Discography { artist: Uuid },
    /// Find a local AniDB title and mapped series.
    AnimeTitles { title: String },
    /// Compare a recording with other saved provider versions.
    RecordingMatches { id: Uuid },
}
impl Metadata {
    pub async fn run(self) -> Result<()> {
        let action = match self.action {
            Action::Enqueue {
                item,
                evidence,
                sections,
                upstream: _,
                retry,
            } => {
                let mut d: heya_metadata_client::api::Discovery = if evidence == "-" {
                    serde_json::from_reader(std::io::stdin().lock())?
                } else {
                    serde_json::from_str(&evidence)?
                };
                d.language.get_or_insert(self.language);
                let pool = local().await?;
                items::enqueue(&pool, &item, d, sections, retry).await?;
                return json(&items::cached(&pool, &item).await?);
            }
            Action::Reindex { library } => {
                return crate::library::reindex(&local().await?, &library).await;
            }
            Action::Refresh { library } => {
                let pool = local().await?;
                let mut tx = pool.begin().await?;
                let id =
                    sqlx::query_scalar("SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
                        AND c.library_path_id IS NULL AND c.key='metadata_lookups' AND c.value='true'
                        WHERE l.name=$1 AND l.removed_at IS NULL FOR SHARE OF l")
                        .bind(library)
                        .fetch_one(&mut *tx)
                        .await
                        .context("expected a library with metadata lookups enabled")?;
                let queued = recheck(&mut tx, Recheck::Library(id)).await?;
                tx.commit().await?;
                return json(&serde_json::json!({"queued":queued}));
            }
            Action::Backfill {
                series: Some(id), ..
            } => {
                let token = std::env::var("HEYA_METADATA_TOKEN")
                    .context("set HEYA_METADATA_TOKEN to your installation's metadata token")?;
                let client = crate::outbound::metadata(&self.url, &token)?;
                let checked = hierarchy::reconcile_series(&local().await?, &client, id).await?;
                return json(&serde_json::json!({"checked": checked}));
            }
            Action::Backfill {
                series: None,
                library,
                limit,
                retry_errors,
            } => {
                let queued =
                    hierarchy::backfill(&local().await?, library.as_deref(), limit, retry_errors)
                        .await?;
                return json(&serde_json::json!({"queued": queued}));
            }
            Action::QueueDisplayLinks {
                library,
                item,
                limit,
                retry_errors,
            } => {
                let queued = display_links::queue(
                    &local().await?,
                    library.as_deref(),
                    item,
                    limit,
                    retry_errors,
                )
                .await?;
                return json(&serde_json::json!({"queued": queued}));
            }
            Action::Edit { item, fields } => {
                let fields: serde_json::Value = serde_json::from_str(&fields)?;
                let id = Uuid::parse_str(&item).context("expected a local entity UUID")?;
                writer::replace_overrides(&local().await?, id, fields).await?;
                return Ok(());
            }
            Action::Select { item, choice } => {
                let pool = local().await?;
                items::select(&pool, &item, choice).await?;
                return json(&items::cached(&pool, &item).await?);
            }
            Action::Cached { item } => return json(&items::cached(&local().await?, &item).await?),
            remote => remote,
        };
        let token = std::env::var("HEYA_METADATA_TOKEN")
            .context("set HEYA_METADATA_TOKEN to your installation's metadata token")?;
        let client = crate::outbound::metadata(&self.url, &token)?;
        let lang = Some(self.language.as_str());
        match action {
            Action::Sync => json(
                &sync::tick(
                    &local().await?,
                    &client,
                    true,
                    &mut sync::Consumer::default(),
                )
                .await?,
            ),
            Action::Enqueue { .. }
            | Action::Edit { .. }
            | Action::Select { .. }
            | Action::Reindex { .. }
            | Action::Refresh { .. }
            | Action::Backfill { .. }
            | Action::QueueDisplayLinks { .. }
            | Action::Cached { .. } => {
                unreachable!()
            }
            Action::Search { query, kind } => json(
                &client
                    .search(&Search {
                        q: query,
                        kind,
                        language: Some(self.language),
                        ..Default::default()
                    })
                    .await?,
            ),
            Action::Get { id } => match client.record(id, lang, None).await? {
                Read::Found { value, .. } => json(&value),
                Read::Pending(receipt) => json(&serde_json::json!({
                    "state":"pending","request_id":receipt.id,"retry_after":receipt.retry_after.as_secs()
                })),
                Read::Redirect(target) => {
                    json(&serde_json::json!({"state":"redirect","target":target}))
                }
                Read::Unchanged { .. } => anyhow::bail!("unexpected conditional response"),
            },
            Action::Sources { id } => json(&client.sources(id, lang).await?),
            Action::Links {
                id,
                relation,
                offset,
            } => json(
                &client
                    .links(
                        id,
                        &LinkQuery {
                            relation,
                            offset,
                            language: Some(self.language),
                            ..Default::default()
                        },
                    )
                    .await?,
            ),
            Action::Discography { artist } => json(&client.discography(artist).await?),
            Action::AnimeTitles { title } => json(&client.anime_titles(&title).await?),
            Action::RecordingMatches { id } => json(&client.recording_matches(id).await?),
        }
    }
}

async fn local() -> Result<sqlx::PgPool> {
    let pool = crate::db::connect().await?;
    crate::db::ready(&pool).await?;
    Ok(pool)
}

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
