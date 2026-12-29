//! An entry that took its ID from a tag, and the ID is of an artist with a
//! wholly other name, such as a guest's ID on the album artist. The ID is not
//! evidence for the entry: it is rejected, and the entry's files are published
//! again. Albums of a second entry go back to the one that keeps the name, and
//! an entry that keeps its albums is matched by name. A rejected ID stays out
//! of later scans.
//!
//! A name that is only partly alike, such as one word more, needs support too:
//! a matched album or song of the entry that is by the record of the ID. An ID
//! of one artist of a joint name is wrong whatever the albums say, as such an
//! album credits every one of them.

use super::{Check, Fill, PATIENCE, RETRY, profile, split, split::SOON, stamp};
use crate::library::{artist_key, is_joint};
use crate::metadata::{
    PROVIDER_ORDINAL, snapshots, tag_mbid,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use futures_util::{StreamExt, stream};
use heya_metadata_client::{Client, Uuid};
use sqlx::PgPool;
use std::{collections::HashSet, time::Instant};

/// Entries repaired in a run, as each one is published again.
const MOVED: usize = 4;
/// Records read at once, as most entries need only the read.
const READS: usize = 8;
/// IDs in an entry's own files that are read to find the right one.
const CANDIDATES: i64 = 16;

#[derive(sqlx::FromRow)]
struct Entry {
    library: Uuid,
    artist: Uuid,
    key: String,
    name: String,
    /// The title that its record gave.
    shown: String,
    /// The tagged ID, which is also the bound one.
    bound: String,
    record: Uuid,
}

impl Entry {
    /// What the check reads of it.
    fn stamp(&self) -> u64 {
        stamp((&self.name, &self.bound, self.record))
    }
}

/// The ID in the entry's own files whose record spells its name. Only for the
/// entry that keeps the name: the files of a second entry move to that one.
async fn right(pool: &PgPool, client: &Client, entry: &Entry, wrong: Uuid) -> Result<Option<Uuid>> {
    if entry.key != artist_key(&entry.name) {
        return Ok(None);
    }
    let tagged: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT lower(btrim(d.value)) FROM (
             SELECT t.id FROM entity_specs a JOIN entities t ON a.kind='album' AND t.parent_id=a.id
             WHERE a.primary_artist_id=$1
             UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=$1
         ) songs
         JOIN entity_files x ON x.entity_id=songs.id
         JOIN file_details d ON d.file_id=x.file_id
           AND d.key IN ('probe_music_tag_musicbrainz_artistid',
                         'probe_music_tag_musicbrainz_albumartistid')
         ORDER BY 1 LIMIT $2",
    )
    .bind(entry.artist)
    .bind(CANDIDATES)
    .fetch_all(pool)
    .await?;
    let mut found = None;
    for id in tagged.iter().filter_map(|id| tag_mbid(id)) {
        if id == wrong {
            continue;
        }
        let Some(record) = profile(client, id).await else {
            return Ok(None);
        };
        if record.mbid == Some(id) && record.spells(&entry.name) {
            // Two artists of this name: neither is certain.
            if found.is_some() {
                return Ok(None);
            }
            found = Some(id);
        }
    }
    Ok(found)
}

/// Whether a matched album or song of the entry is by the bound record: it
/// credits the record, or the record's discography lists it. None while that is
/// not known yet.
async fn supported(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    entry: &Entry,
    bound: Uuid,
    until: Instant,
) -> Result<Option<bool>> {
    // Whether it is an album still being matched, its title and its record.
    let items: Vec<(bool, String, Option<Uuid>)> = sqlx::query_as(
        "WITH songs AS (
             SELECT t.id FROM entity_specs a JOIN entities t ON a.kind='album' AND t.parent_id=a.id
             WHERE a.primary_artist_id=$1
             UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=$1
         ), items AS (
             SELECT id FROM songs
             UNION SELECT t.parent_id FROM songs JOIN entities t ON t.id=songs.id
             UNION SELECT id FROM entity_specs WHERE kind='album' AND primary_artist_id=$1
         )
         SELECT e.kind='album' AND m.match_state IN ('queued','pending'),e.title,
             CASE WHEN m.match_state='ready' THEN m.provider_entity_key END
         FROM items JOIN entities e ON e.id=items.id
         JOIN entity_metadata m ON m.entity_id=e.id
         ORDER BY e.kind,e.id",
    )
    .bind(entry.artist)
    .fetch_all(pool)
    .await?;
    if items.iter().any(|item| item.0) {
        return Ok(None);
    }
    let records: Vec<Uuid> = items.iter().filter_map(|item| item.2).collect();
    for chunk in records.chunks(4) {
        if !state.read_credits(pool, client, chunk, until).await? {
            state.next = Some(Instant::now() + SOON);
            return Ok(None);
        }
        if chunk.iter().any(|record| {
            state.credits[record]
                .iter()
                .any(|c| c.record == Some(entry.record) || c.mbid == Some(bound))
        }) {
            return Ok(Some(true));
        }
    }
    let read = tokio::time::timeout(PATIENCE, client.discography(entry.record));
    let Ok(Ok(found)) = read.await else {
        return Ok(None);
    };
    let listed: HashSet<String> = found
        .items
        .iter()
        .flat_map(|item| item.aliases.iter().chain([&item.title]))
        .map(|text| split::title(text))
        .collect();
    Ok(Some(
        items
            .iter()
            .any(|item| listed.contains(&split::title(&item.1))),
    ))
}

/// Another entry of this name has this ID.
async fn held(pool: &PgPool, entry: &Entry, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entities e
             JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key='musicbrainz'
               AND lower(d.value)=$3
             WHERE e.library_id=$1 AND e.kind='artist' AND e.available AND e.id<>$2
               AND lower(btrim(e.title))=lower(btrim($4)))",
    )
    .bind(entry.library)
    .bind(entry.artist)
    .bind(id.to_string())
    .bind(&entry.name)
    .fetch_one(pool)
    .await
}

/// Reject the ID and drop what it matched. The `moving` albums go to the entry
/// that has the `right` ID. False when the entry changed.
async fn unbind(
    pool: &PgPool,
    entry: &Entry,
    wrong: Uuid,
    right: Option<Uuid>,
    moving: &[Uuid],
) -> Result<bool> {
    let job = match work::Job::find(pool, entry.artist).await {
        Ok(job) => job,
        Err(sqlx::Error::RowNotFound) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if job.match_state != "ready" || job.review_choice_key.is_some() {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(false);
    }
    // The entry that keeps the name remembers it too: a second entry can lose
    // all its albums and be removed.
    sqlx::query(
        "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
         SELECT 'detail',e.id,'musicbrainz_rejected',
                coalesce((SELECT max(ordinal)+1 FROM entity_fields
                    WHERE field_type='detail' AND entity_id=e.id AND key='musicbrainz_rejected'),0),$3
         FROM entities e WHERE e.library_id=$1 AND e.kind='artist'
           AND (e.id=$2 OR e.entity_key=$4)
           AND NOT EXISTS (SELECT FROM entity_fields r WHERE r.field_type='detail' AND r.entity_id=e.id
               AND r.key='musicbrainz_rejected' AND r.value=$3)",
    )
    .bind(entry.library)
    .bind(entry.artist)
    .bind(wrong.to_string())
    .bind(artist_key(&entry.name))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM entity_fields
         WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND lower(value)=$2",
    )
    .bind(entry.artist)
    .bind(wrong.to_string())
    .execute(&mut *tx)
    .await?;
    // A split artist gets its ID back from these rows on the next scan.
    sqlx::query(
        "UPDATE music_contributors c SET musicbrainz_key=$4 FROM entities e
         WHERE e.id=c.entity_id AND e.library_id=$1 AND c.source='local'
           AND c.musicbrainz_key=$3
           AND (c.artist_id=$2 OR lower(btrim(c.name))=lower(btrim($5)))",
    )
    .bind(entry.library)
    .bind(entry.artist)
    .bind(wrong)
    .bind(right)
    .bind(&entry.name)
    .execute(&mut *tx)
    .await?;
    // An artist's year comes from its record.
    sqlx::query(
        "UPDATE entities SET year=NULL WHERE id=$1 AND NOT EXISTS (
             SELECT FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='year')",
    )
    .bind(entry.artist)
    .execute(&mut *tx)
    .await?;
    snapshots::clear_projection(&mut tx, entry.artist).await?;
    // Publishing the files asks for a new lookup.
    sqlx::query("DELETE FROM entity_metadata WHERE entity_id=$1")
        .bind(entry.artist)
        .execute(&mut *tx)
        .await?;
    if let Some(right) = right
        && !moving.is_empty()
    {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',id,'namesake_artist',0,$2 FROM entities WHERE id=ANY($1)
             ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value",
        )
        .bind(moving)
        .bind(right.to_string())
        .execute(&mut *tx)
        .await?;
    } else if let Some(right) = right {
        sqlx::query(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             VALUES('detail',$1,'musicbrainz',0,$2)
             ON CONFLICT(entity_id,key,ordinal) WHERE field_type='detail' DO UPDATE SET value=excluded.value",
        )
        .bind(entry.artist)
        .bind(right.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    state: &mut Fill,
    until: Instant,
) -> Result<()> {
    // A matched artist that shows another name than its files give it.
    let sql = format!(
        "SELECT l.id AS library,e.id AS artist,e.entity_key AS key,e.title AS name,
                e.display_title AS shown,o.value AS bound,m.provider_entity_key AS record
         FROM {ACTIVE_LIBRARIES}
         JOIN entities e ON e.library_id=l.id AND e.kind='artist'
           AND lower(e.title)<>lower(e.display_title)
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
           AND m.provider_entity_key IS NOT NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         JOIN entity_fields o ON o.field_type='detail' AND o.entity_id=e.id AND o.key='musicbrainz' AND o.ordinal=0
         WHERE l.kind='music'
           AND EXISTS (SELECT FROM entity_fields p WHERE p.field_type='detail' AND p.entity_id=e.id
               AND p.key='musicbrainz' AND p.ordinal>=$1 AND lower(p.value)=lower(o.value))
           AND NOT EXISTS (SELECT FROM entity_fields v
               WHERE v.field_type='edit' AND v.entity_id=e.id AND v.key='title')
           -- A choice made by hand for a file wins over this check.
           AND NOT EXISTS (SELECT FROM entity_specs a
               JOIN entities t ON a.kind='album' AND t.parent_id=a.id
               JOIN entity_files x ON x.entity_id=t.id
               JOIN file_details d ON d.file_id=x.file_id AND d.key='assigned'
               WHERE a.primary_artist_id=e.id)
         ORDER BY e.id"
    );
    let mut entries: Vec<Entry> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(PROVIDER_ORDINAL)
        .fetch_all(pool)
        .await?;
    // The doubtful ones first: a joint name, or no word of it on the record.
    entries.sort_by_cached_key(|entry| {
        let shown = split::words(&entry.shown);
        !is_joint(&entry.name) && split::words(&entry.name).iter().any(|w| shown.contains(w))
    });
    entries.retain(|entry| {
        // A record that shows our name needs no read.
        let words = split::plain(&entry.name);
        !state.is_settled(Check::Foreign, entry.artist, entry.stamp())
            && (words.is_empty() || words != split::plain(&entry.shown))
            && state
                .tried
                .get(&entry.artist)
                .is_none_or(|at| *at <= Instant::now())
    });
    let mut reads = stream::iter(entries)
        .map(|entry| async move {
            let record = profile(client, entry.record).await;
            (entry, record)
        })
        .buffered(READS);
    let mut moved = 0;
    while let Some((entry, record)) = reads.next().await {
        if moved == MOVED || Instant::now() > until {
            state.next = Some(Instant::now() + SOON);
            break;
        }
        let seen = entry.stamp();
        let Some(wrong) = tag_mbid(&entry.bound) else {
            continue;
        };
        // A read that fails must not hold up the entries behind it.
        let Some(record) = record else {
            state.tried.insert(entry.artist, Instant::now() + RETRY);
            continue;
        };
        let member = record.member(&entry.name);
        if record.mbid != Some(wrong) || !member && record.close(&entry.name) {
            state.settle(Check::Foreign, entry.artist, seen);
            continue;
        }
        // Partly alike: the entry's own albums and songs decide.
        if !member && record.fits(&entry.name) {
            match supported(pool, client, state, &entry, wrong, until).await? {
                Some(false) => {}
                Some(true) => {
                    state.settle(Check::Foreign, entry.artist, seen);
                    continue;
                }
                None => continue,
            }
        }
        if split::holds_albums(pool, entry.artist).await? {
            tracing::info!(target: "heya::metadata::wrong_artists::foreign", artist=%entry.name, entry=%entry.artist,
                "the entry stays: it has held albums");
            state.settle(Check::Foreign, entry.artist, seen);
            continue;
        }
        let right = right(pool, client, &entry, wrong).await?;
        let moving: Vec<Uuid> = match right {
            Some(right) if held(pool, &entry, right).await? => {
                sqlx::query_scalar(
                    "SELECT id FROM entity_specs WHERE kind='album' AND primary_artist_id=$1",
                )
                .bind(entry.artist)
                .fetch_all(pool)
                .await?
            }
            _ => Vec::new(),
        };
        if !unbind(pool, &entry, wrong, right, &moving).await? {
            continue;
        }
        tracing::info!(target: "heya::metadata::wrong_artists::foreign", artist=%entry.name, id=%wrong, ?right,
            "the tagged ID is of an artist with another name");
        moved += 1;
        if !moving.is_empty() {
            crate::library::republish_albums(pool, entry.library, &moving).await?;
        }
        crate::library::republish_artist(pool, entry.library, entry.artist).await?;
    }
    Ok(())
}
