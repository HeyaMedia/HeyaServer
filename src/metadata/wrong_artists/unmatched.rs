//! Bind an artist without a match to the artist record that its albums credit.
//! Every matched album must credit the same single main artist, under a record
//! whose title or alias is our name. Two records, a joint credit or another
//! name leave the artist for review.

use super::{Check, Fill, RETRY, split, stamp};
use crate::metadata::{
    hierarchy,
    kept::{self, Kept},
    snapshots::{self, Proof},
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::time::Instant;

/// The albums of unmatched artists, kept between rounds.
pub(super) type Rows = Kept<Album>;

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Album {
    artist: Uuid,
    name: String,
    /// None for an album without a match.
    record: Option<Uuid>,
    /// Its matching has not finished.
    waiting: bool,
}

/// A few artists in a run, as each one is written.
const BOUND: usize = 4;

/// The unmatched artists with their albums, of all or of the `only` artists.
async fn unbound(pool: &PgPool, only: Option<&[Uuid]>) -> sqlx::Result<Vec<Album>> {
    let narrow = only.map_or("", |_| " AND e.id=ANY($1)");
    let sql = format!(
        "SELECT e.id AS artist,e.title AS name,
                CASE WHEN am.match_state='ready' THEN am.provider_entity_key END AS record,
                coalesce(am.match_state,'queued') IN ('queued','pending') AS waiting
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id
           AND m.match_state IN ('needs_review','no_match') AND m.provider_entity_key IS NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN entities a ON a.parent_id=e.id AND a.kind='album' AND a.available
         LEFT JOIN entity_metadata am ON am.entity_id=a.id
         WHERE l.kind='music' AND lower(btrim(e.title))<>'various artists'{narrow}
         ORDER BY e.id,a.id"
    );
    let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql));
    if let Some(only) = only {
        query = query.bind(only);
    }
    query.fetch_all(pool).await
}

/// What the check reads of an unmatched artist.
fn entry_stamp(entry: &[Album]) -> u64 {
    stamp((
        entry.first().map(|album| &album.name),
        entry
            .iter()
            .map(|album| (album.record, album.waiting))
            .collect::<Vec<_>>(),
    ))
}

pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let scope = state.unmatched.scope(pool, kept::ARTISTS).await?;
    let rows = unbound(pool, scope.only.as_deref()).await?;
    let albums = state.unmatched.update(scope, rows, |album| album.artist);
    let mut bound = 0;
    for entry in albums.chunk_by(|a, b| a.artist == b.artist) {
        let artist = &entry[0];
        let records: Vec<Uuid> = entry.iter().filter_map(|album| album.record).collect();
        let seen = entry_stamp(entry);
        if records.is_empty()
            || entry.iter().any(|album| album.waiting)
            || state.is_settled(Check::Unmatched, artist.artist, seen)
            || state
                .tried
                .get(&artist.artist)
                .is_some_and(|at| *at > Instant::now())
        {
            continue;
        }
        if !state.read_credits(pool, client, &records, until).await? {
            break;
        }
        let mut credited = records
            .iter()
            .map(|record| split::sole(&state.credits[record]).map(|(record, _)| record));
        let first = credited.next().flatten();
        let Some(target) = first.filter(|_| credited.all(|other| other == first)) else {
            state
                .settled
                .insert((Check::Unmatched, artist.artist), seen);
            continue;
        };
        let current = unbound(pool, Some(&[artist.artist])).await?;
        if entry_stamp(&current) != seen {
            state.unmatched.replace(artist.artist, current);
            continue;
        }
        let job = match work::Job::find(pool, artist.artist).await {
            Ok(job) => job,
            Err(sqlx::Error::RowNotFound) => continue,
            Err(error) => return Err(error.into()),
        };
        if !matches!(job.match_state.as_str(), "needs_review" | "no_match")
            || job.provider.is_some()
            || job.review_choice_key.is_some()
        {
            continue;
        }
        match snapshots::bind_credited(pool, client, &job, target, &artist.name, cache).await? {
            Proof::Bound => {
                tracing::info!(artist=%artist.name, record=%target, albums=records.len(),
                    "its albums credit one artist of this name");
                bound += 1;
                if bound == BOUND {
                    break;
                }
            }
            // The service is still fetching the record. Ask again later.
            Proof::Waiting => {
                state
                    .tried
                    .insert(artist.artist, Instant::now() + super::PAUSE);
            }
            Proof::No => {
                state
                    .settled
                    .insert((Check::Unmatched, artist.artist), seen);
                state.tried.insert(artist.artist, Instant::now() + RETRY);
            }
        }
    }
    // More are waiting than one run binds.
    if bound == BOUND {
        state.next = Some(Instant::now() + split::SOON);
    }
    Ok(())
}
