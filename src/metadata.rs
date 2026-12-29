//! Direct catalogue reads are stateless. Library operations persist locally.
pub mod acoustic;
pub mod acoustid;
mod artist_releases;
pub mod checks;
pub mod collections;
pub mod copies;
pub mod credits;
pub mod display_links;
pub mod documents;
mod edits;
pub mod episodes;
pub mod evidence;
pub mod explicit;
pub mod hierarchy;
pub mod items;
mod keywords;
pub mod other_names;
pub mod ratings;
pub mod service;
pub mod sure_album;
pub use ratings::{RATED, RATED_IDS, RATING, SETTING as RATING_COUNTRY, country as rating_country};
pub mod snapshots;
pub mod storefront;
pub mod work;
pub mod writer;
pub use acoustic::{
    FingerprintCandidate, FingerprintMatch, FingerprintSummary,
    candidates as fingerprint_candidates, matches as fingerprint_matches,
    summary as fingerprint_summary,
};
pub use artist_releases::run as read_artist_releases;
use clap::{Args, Subcommand};
pub use display_links::display_links;
pub use documents::{document, gc_documents};
pub use edits::{EDIT_ORDINAL, apply_edits, record, record_date, restore_edits, set_edit};
pub use episodes::{ListedEpisode, SeasonList};
pub use evidence::load_local as local_evidence;
pub use evidence::{everyone, name_key, performer, scope_series_ids, tag_mbid, usable_claim};
use heya_metadata_client::Uuid;
pub use hierarchy::parts;
pub use hierarchy::queue as queue_hierarchy;
pub use items::enqueue_library;
pub use items::{
    pin, retry_in, review_candidates, review_client, review_search, same_runtime, select_in,
    start_root,
};
pub use keywords::fill_keywords;
pub use snapshots::{Recheck, clear_projection as clear_match, recheck, relanguage};
pub use storefront::queue as queue_store_tags;
pub use writer::{NFO_ORDINAL, PROVIDER_ORDINAL, set_title};

#[derive(Args)]
pub struct Metadata {
    /// Address of the metadata service, instead of the one of this server.
    #[arg(long)]
    pub url: Option<String>,
    #[arg(long, default_value = "en-US", global = true)]
    pub language: String,
    #[command(subcommand)]
    pub action: Action,
}
#[derive(Subcommand)]
pub enum Action {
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
type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
