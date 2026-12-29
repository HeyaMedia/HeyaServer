//! Bind an artist without a match to the artist record that its albums and
//! songs credit. Of all credits of the matched ones, exactly one record must be
//! under our name. When none is, every matched album must credit the same
//! single main artist. A record that only a shop knows does not stand against the one
//! MusicBrainz artist of the name, when an album credited to that artist is
//! borne out by its files. The record's title or alias must be our name, but for
//! accents, punctuation and a "the" in front, so two
//! records, a joint credit or another name leave the artist for review.

use super::{Check, Credit, Fill, RETRY, forget, split, stamp};
use crate::metadata::{
    hierarchy,
    kept::{self, Kept},
    snapshots::{self, Proof},
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// The albums and songs of unmatched artists, kept between rounds.
pub(super) type Rows = Kept<Album>;

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Album {
    artist: Uuid,
    name: String,
    /// The album or song.
    item: Uuid,
    /// False for a song.
    album: bool,
    /// None without a match.
    record: Option<Uuid>,
    /// Its matching has not finished.
    waiting: bool,
}

/// What a run may spend on reading, also when the checks before took long.
const READING: Duration = Duration::from_secs(10);
/// A few artists in a run, as each one is written.
const BOUND: usize = 48;

/// The unmatched artists with their albums and songs, of all or of the `only`
/// artists.
async fn unbound(pool: &PgPool, only: Option<&[Uuid]>) -> sqlx::Result<Vec<Album>> {
    let narrow = only.map_or("", |_| " AND e.id=ANY($1)");
    let sql = format!(
        "SELECT e.id AS artist,e.title AS name,i.id AS item,i.album,
                CASE WHEN am.match_state='ready' THEN am.provider_entity_key END AS record,
                coalesce(am.match_state IN ('queued','pending'),i.album) AS waiting
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist' AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id
           AND m.match_state IN ('needs_review','no_match') AND m.provider_entity_key IS NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         CROSS JOIN LATERAL (
             SELECT a.id,true AS album FROM entities a
             WHERE a.parent_id=e.id AND a.kind='album' AND a.available
             UNION
             SELECT t.id,false FROM entities a
             JOIN entities t ON t.parent_id=a.id AND t.kind='track' AND t.available
             WHERE a.parent_id=e.id AND a.kind='album' AND a.available
             UNION
             SELECT t.id,false FROM item_credits c
             JOIN entities t ON c.credit_type='artist' AND t.id=c.entity_id AND t.kind='track' AND t.available
             WHERE c.artist_id=e.id
         ) i
         LEFT JOIN entity_metadata am ON am.entity_id=i.id
         WHERE l.kind='music' AND lower(btrim(e.title))<>'various artists'{narrow}
         ORDER BY e.id,i.id"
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
            .map(|item| (item.album, item.record, item.waiting))
            .collect::<Vec<_>>(),
    ))
}

/// The one MusicBrainz artist among the credits under a name. Records that
/// only a shop knows are not counted.
fn only_known<'a>(
    credits: impl Iterator<Item = &'a Credit>,
    under: impl Fn(&&Credit) -> bool,
) -> Option<Uuid> {
    let known: BTreeSet<Uuid> = credits
        .filter(under)
        .filter(|credit| credit.mbid.is_some())
        .filter_map(|credit| credit.record)
        .collect();
    known.first().copied().filter(|_| known.len() == 1)
}

pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    cache: &mut hierarchy::EditionCache,
    until: Instant,
) -> Result<()> {
    let scope = state
        .unmatched
        .scope(pool, "kept_unmatched", kept::ARTISTS)
        .await?;
    let rows = unbound(pool, scope.only.as_deref()).await?;
    let albums = state.unmatched.update(scope, rows, |album| album.artist);
    let open: Vec<Uuid> = albums
        .chunk_by(|a, b| a.artist == b.artist)
        // Without a record, or with an album that is still being matched, an
        // entry comes back when that changes.
        .filter(|entry| {
            entry.iter().any(|item| item.record.is_some())
                && !entry.iter().any(|item| item.album && item.waiting)
                && !state.is_settled(Check::Unmatched, entry[0].artist, entry_stamp(entry))
        })
        .map(|entry| entry[0].artist)
        .collect();
    state.unmatched.keep(pool, "kept_unmatched", &open).await?;
    // Read ahead for every artist that is due. An artist is settled when all of
    // their records are read, so those that miss the fewest go first.
    let mut due: Vec<Vec<Uuid>> = albums
        .chunk_by(|a, b| a.artist == b.artist)
        .filter(|entry| {
            !entry.iter().any(|item| item.album && item.waiting)
                && !state.is_settled(Check::Unmatched, entry[0].artist, entry_stamp(entry))
        })
        .map(|entry| {
            let records = entry.iter().filter_map(|item| item.record);
            records
                .filter(|record| !state.credits.contains_key(record))
                .collect()
        })
        .collect();
    due.sort_by_key(Vec::len);
    let due = due.concat();
    let until = until.max(Instant::now() + READING);
    // False leaves some for the next run.
    if !state.read_credits(pool, client, &due, until).await? {
        state.next = Some(Instant::now() + split::SOON);
    }
    let mut bound = 0;
    let (mut waiting, mut refused) = (Vec::new(), Vec::new());
    for entry in albums.chunk_by(|a, b| a.artist == b.artist) {
        let artist = &entry[0];
        let records: Vec<Uuid> = entry.iter().filter_map(|item| item.record).collect();
        let seen = entry_stamp(entry);
        if records.is_empty()
            || entry.iter().any(|item| item.album && item.waiting)
            || state.is_settled(Check::Unmatched, artist.artist, seen)
            || state
                .tried
                .get(&artist.artist)
                .is_some_and(|at| *at > Instant::now())
        {
            continue;
        }
        if records
            .iter()
            .any(|record| !state.credits.contains_key(record))
        {
            continue;
        }
        let name = split::plain(&artist.name);
        let under = |credit: &&Credit| !name.is_empty() && split::plain(&credit.name) == name;
        let named: BTreeSet<Uuid> = records
            .iter()
            .flat_map(|record| &state.credits[record])
            .filter(under)
            .filter_map(|credit| credit.record)
            .collect();
        let target = match named.len() {
            0 => {
                let mut albums = entry
                    .iter()
                    .filter(|item| item.album)
                    .filter_map(|item| item.record)
                    .map(|record| split::sole(&state.credits[&record]).map(|(record, _)| record));
                let first = albums.next().flatten();
                first.filter(|_| albums.all(|other| other == first))
            }
            // A song that is still being matched can name a second one.
            1 if entry.iter().any(|item| item.waiting) => continue,
            1 => named.first().copied(),
            _ => {
                let Some(known) = only_known(records.iter().flat_map(|r| &state.credits[r]), under)
                else {
                    state.settle(Check::Unmatched, artist.artist, seen);
                    continue;
                };
                if entry.iter().any(|item| item.waiting) {
                    continue;
                }
                let mut proven = Some(false);
                for item in entry.iter().filter(|item| item.album) {
                    let Some(record) = item.record else { continue };
                    if !state.credits[&record]
                        .iter()
                        .any(|credit| under(&credit) && credit.record == Some(known))
                    {
                        continue;
                    }
                    match split::borne_out(pool, client, item.item, record).await? {
                        Some(true) => {
                            proven = Some(true);
                            break;
                        }
                        Some(false) => {}
                        None => proven = None,
                    }
                }
                let Some(proven) = proven else {
                    state
                        .tried
                        .insert(artist.artist, Instant::now() + super::PAUSE);
                    continue;
                };
                if !proven {
                    tracing::info!(target: "heya::metadata::wrong_artists::unmatched", artist=%artist.name, record=%known,
                        "no album bears out the MusicBrainz artist of this name");
                }
                proven.then_some(known)
            }
        };
        let Some(target) = target else {
            state.settle(Check::Unmatched, artist.artist, seen);
            continue;
        };
        if split::holds_albums(pool, artist.artist).await? {
            tracing::info!(target: "heya::metadata::wrong_artists::unmatched", artist=%artist.name, entry=%artist.artist,
                "the entry stays: it has held albums");
            state.settle(Check::Unmatched, artist.artist, seen);
            continue;
        }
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
                tracing::info!(target: "heya::metadata::wrong_artists::unmatched", artist=%artist.name, record=%target, items=records.len(),
                    "its albums and songs credit one artist of this name");
                bound += 1;
                if bound == BOUND {
                    break;
                }
            }
            // The service is still fetching the record. Ask again later.
            Proof::Waiting => {
                waiting.push(artist.name.as_str());
                state
                    .tried
                    .insert(artist.artist, Instant::now() + super::PAUSE);
            }
            // The record can have been merged since the credits were read. Read
            // them again once.
            Proof::No if state.reread.insert(target) => {
                for record in &records {
                    // Several items can share a record, which is gone by then.
                    if state.credits.get(record).is_some_and(|credits| {
                        credits.iter().any(|credit| credit.record == Some(target))
                    }) {
                        state.credits.remove(record);
                        forget(&mut *pool.acquire().await?, *record).await?;
                    }
                }
                state.next = Some(Instant::now() + split::SOON);
            }
            Proof::No => {
                refused.push(artist.name.as_str());
                state.settle(Check::Unmatched, artist.artist, seen);
                state.tried.insert(artist.artist, Instant::now() + RETRY);
            }
        }
    }
    if bound + waiting.len() + refused.len() > 0 {
        let (held, no) = (waiting.len(), refused.len());
        waiting.truncate(5);
        refused.truncate(5);
        tracing::info!(target: "heya::metadata::wrong_artists::unmatched",
            bound,
            held,
            no,
            ?waiting,
            ?refused,
            "linked artists that their albums credit"
        );
    }
    // More are waiting than one run binds.
    if bound == BOUND {
        state.next = Some(Instant::now() + split::SOON);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shop_record_does_not_stand_against_the_musicbrainz_one() {
        let credit = |name: &str, mbid: Option<u128>, record: u128| Credit {
            name: name.into(),
            mbid: mbid.map(Uuid::from_u128),
            record: Some(Uuid::from_u128(record)),
            featured: false,
        };
        let under = |credit: &&Credit| credit.name == "Example";
        let mixed = [
            credit("Example", Some(1), 1),
            credit("Example", None, 2),
            credit("Guest", Some(3), 3),
        ];
        assert_eq!(only_known(mixed.iter(), under), Some(Uuid::from_u128(1)));
        let two = [credit("Example", Some(1), 1), credit("Example", Some(4), 4)];
        assert_eq!(only_known(two.iter(), under), None);
    }
}
