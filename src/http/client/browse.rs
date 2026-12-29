//! Server-owned shelves. Only hydrate the selected IDs and their ancestors.
//! The client can navigate the entire library without downloading the index.

pub mod by_plays;
pub mod copies;
pub use copies::{left_out, left_out_titles};
pub mod dashboard;
mod detail;
pub mod facets;
pub mod filters;
pub mod home;
pub mod listing;
pub mod media;
pub(in crate::http::client) use media::fold_plays;
pub mod page;
pub mod playlist_files;
pub(super) use playlist_files::smart_songs;
pub mod queue;
pub mod recommend;
mod refreshing;
pub mod request;
pub mod saved;
pub mod search;
pub mod shelves;
pub mod smart;
mod sound;
pub mod titles;
use super::*;
use crate::http::bulk;
use facets::*;
use listing::*;
use page::*;
pub use queue::{SongPage, album_copies};
pub use request::listed_songs;
use request::*;
use shelves::*;
pub use smart::SmartRules;
use sqlx::{Postgres, QueryBuilder, types::Json as SqlJson};
use std::collections::{BTreeMap, HashSet};
use titles::*;

pub const YEAR: &str = "b.year";

/// The years of these decades, each named by its first year. An index has the
/// years, and not a decade reckoned from them.
fn decade_years(decades: &[i32]) -> Vec<i32> {
    (decades.iter())
        .filter(|decade| *decade % 10 == 0)
        .flat_map(|decade| *decade..decade.saturating_add(10))
        .collect()
}
pub const COLLECTION_KEY: &str = "coalesce(l.collection_key,l.id::text)";
/// Leave out a collection `l` whose titles are all in one with viewing orders,
/// so that Star Wars is there once.
#[macro_export]
macro_rules! not_covered {
    () => {
        " AND l.id<>ALL(ARRAY(SELECT c.id FROM lists c WHERE c.type='collection'
            AND NOT EXISTS(SELECT FROM list_orders o WHERE o.list_id=c.id)
            AND EXISTS(SELECT FROM lists f WHERE f.type='collection'
              AND EXISTS(SELECT FROM list_orders o WHERE o.list_id=f.id)
              AND NOT EXISTS(SELECT FROM list_items i WHERE i.list_id=c.id
                AND NOT EXISTS(SELECT FROM list_items g WHERE g.list_id=f.id AND g.entity_id=i.entity_id)))))"
    };
}
use crate::not_covered;
const DETAIL_LIMIT: u32 = 200;
/// Rows in a Home or dashboard section page that names no limit.
const SECTION_PAGE: u32 = 24;

use crate::rights::age_open;

/// The songs that these rules of a smart playlist pick, for the tools.
pub async fn songs_by_rules(
    session: &Session,
    pool: &PgPool,
    rules: &Value,
) -> Result<Vec<Uuid>, ApiError> {
    let question = Browse {
        rules: Some(rules.to_string()),
        ..Browse::default()
    };
    playlist_files::ruled_songs(session, pool, &session.rights.libraries, question).await
}

/// Join the title `b` of each row of `$of` by its ID. With the scope in the
/// same step, the planner read the whole library for each of the rows.
#[macro_export]
macro_rules! title_of {
    ($of:literal) => {
        concat!(
            " CROSS JOIN LATERAL (SELECT * FROM entities x WHERE x.id=",
            $of,
            ".entity_id OFFSET 0) b"
        )
    };
}
use crate::title_of;

macro_rules! available_sources {
    () => {
        " FROM (
            SELECT m.file_id FROM entity_files m WHERE m.entity_id=b.id
            UNION ALL
            SELECT m.file_id FROM entities child
            LEFT JOIN entities episode ON b.kind='series' AND episode.parent_id=child.id AND episode.available
            JOIN entity_files m ON m.entity_id=coalesce(episode.id,child.id)
            WHERE b.kind IN ('series','season') AND child.parent_id=b.id AND child.available
        ) sources JOIN library_files f ON f.id=sources.file_id AND f.status='ok'"
    };
}
use available_sources;

macro_rules! embedded_video {
    () => {
        " JOIN file_streams s ON s.file_id=f.id AND s.kind='video' AND s.source='embedded'
          LEFT JOIN library_files_details picture ON picture.file_id=f.id AND picture.ordinal=s.stream_index
            AND picture.key='probe_stream_attached_pic' AND picture.value='true'"
    };
}
use embedded_video;

macro_rules! container_bitrate {
    () => {
        " JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_format_bit_rate' AND d.ordinal=0"
    };
}
use container_bitrate;

/// The tools run the same handlers as the two HTTP routes.
pub type Read = for<'a> fn(
    &'a Session,
    &'a PgPool,
    Value,
) -> futures_util::future::BoxFuture<'a, Result<Value, ApiError>>;

pub async fn page_of(session: &Session, pool: &PgPool, question: Value) -> Result<Value, ApiError> {
    (crate::http::areas().browse_page)(session, pool, question).await
}

pub async fn stats_of(
    session: &Session,
    pool: &PgPool,
    question: Value,
) -> Result<Value, ApiError> {
    (crate::http::areas().play_stats)(session, pool, question).await
}
