//! Durable matching intents reconstructed from local catalog evidence.
use super::{
    Tx, documents, evidence, hierarchy, listed,
    snapshots::{self, Proof},
    work::{self, Job, Lane},
};
use anyhow::{Context, Result, ensure};
use heya_metadata_client::{
    Client, Error, Read, Submission,
    api::{Detail, Discovery, Hit, Lookup, LookupResult, LookupState},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use uuid::Uuid;

fn fingerprint(input: &Discovery) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(input)?)))
}

pub async fn enqueue_library(conn: &mut PgConnection, items: Vec<(Uuid, Discovery)>) -> Result<()> {
    for batch in items.chunks(500) {
        let mut ids = Vec::new();
        let mut languages = Vec::new();
        let mut fingerprints = Vec::new();
        for (id, input) in batch {
            if heya_metadata_client::api::KINDS.contains(&input.kind.as_str()) {
                ids.push(*id);
                languages.push(
                    heya_metadata_client::api::locale(input.language.as_deref()).unwrap_or("en-US"),
                );
                fingerprints.push(fingerprint(input)?);
            }
        }
        if ids.is_empty() {
            continue;
        }
        // A rescan can preserve the local UUID while replacing the provider identity.
        // Remove the previous edition in the same transaction as the new intent.
        let mut tx = conn.begin().await?;
        let updates: Vec<(Uuid, bool)> = sqlx::query_as(
            "INSERT INTO entity_metadata AS m(entity_id,language,evidence_fingerprint,next_retry_at)
            SELECT e.id,coalesce((SELECT value FROM libraries_config g WHERE g.library_id=l.id
                    AND g.library_path_id IS NULL AND g.key='metadata_language'),x.language),
                x.fingerprint,now() FROM unnest($1::uuid[],$2::text[],$3::text[]) x(id,language,fingerprint)
            JOIN entities e ON e.id=x.id AND e.available
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
              AND c.key='metadata_lookups' AND c.value='true'
            ORDER BY e.id ON CONFLICT(entity_id) DO UPDATE SET
                match_state='queued',next_retry_at=now(),attempts=0,last_error=NULL,
                evidence_fingerprint=excluded.evidence_fingerprint,language=excluded.language,
                provider_entity_key=NULL,document_key=NULL,refreshed_at=NULL,
                lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=NULL,dismissed_fingerprint=NULL
            WHERE m.evidence_fingerprint IS DISTINCT FROM excluded.evidence_fingerprint
              AND m.dismissed_fingerprint IS DISTINCT FROM excluded.evidence_fingerprint
              -- A new lookup by itself could accept what a person took back.
              AND m.dismissed_fingerprint IS DISTINCT FROM 'undone'
              AND m.review_choice_key IS NULL
            RETURNING m.entity_id, OLD.provider_entity_key IS NOT NULL OR OLD.document_key IS NOT NULL",
        )
        .bind(ids)
        .bind(languages)
        .bind(fingerprints)
        .fetch_all(&mut *tx)
        .await?;
        for (id, was_bound) in updates {
            if was_bound {
                let year = batch
                    .iter()
                    .find(|(key, _)| *key == id)
                    .and_then(|(_, input)| input.year);
                // A year typed by hand stays.
                sqlx::query(
                    "UPDATE entities SET year=$2 WHERE id=$1 AND NOT EXISTS (
                         SELECT FROM entity_overrides WHERE entity_id=$1 AND key='year')",
                )
                .bind(id)
                .bind(year)
                .execute(&mut *tx)
                .await?;
                snapshots::clear_projection(&mut tx, id).await?;
            }
        }
        tx.commit().await?;
    }
    Ok(())
}

pub async fn enqueue(
    pool: &PgPool,
    item: &str,
    requested: Discovery,
    sections: Vec<String>,
    retry: bool,
) -> Result<()> {
    let id = Uuid::parse_str(item).context("expected a local entity UUID")?;
    let language = heya_metadata_client::api::locale(requested.language.as_deref())
        .context("unsupported language")?;
    let mut tx = pool.begin().await?;
    let evidence = evidence::load(&mut tx, id, Some(language))
        .await?
        .context("entity has no matching evidence")?;
    ensure!(
        sections.is_empty(),
        "queued lookups use the local catalog evidence"
    );
    ensure!(
        evidence.kind == requested.kind
            && (requested.ids.is_empty() || requested.ids == evidence.ids)
            && requested
                .query
                .as_ref()
                .is_none_or(|value| evidence.query.as_ref() == Some(value))
            && requested
                .year
                .is_none_or(|value| evidence.year == Some(value))
            && (requested.hints.is_none()
                || serde_json::to_value(&requested.hints)?
                    == serde_json::to_value(&evidence.hints)?),
        "lookup evidence differs from the local catalog"
    );
    sqlx::query("INSERT INTO entity_metadata AS m(entity_id,language,next_retry_at)
        SELECT e.id,$2,now() FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
          AND c.key='metadata_lookups' AND c.value='true' WHERE e.id=$1 AND e.available
        ON CONFLICT(entity_id) DO UPDATE SET match_state='queued',next_retry_at=now(),attempts=0,
            language=excluded.language,last_error=NULL,review_choice_key=NULL,
            dismissed_fingerprint=CASE WHEN m.dismissed_fingerprint='undone' THEN 'undone' END,
            lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=$4
        WHERE $3 AND m.match_state NOT IN ('queued','pending')")
        .bind(id).bind(language).bind(retry).bind(Uuid::now_v7()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// A library can contain available roots from before lookups were enabled.
/// A retry must be able to start their first lookup without a rescan.
pub(crate) async fn start_root(conn: &mut PgConnection, id: Uuid) -> Result<bool> {
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entities e JOIN libraries l ON l.id=e.library_id
           JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
             AND c.key='metadata_lookups' AND c.value='true'
           WHERE e.id=$1 AND e.available AND l.removed_at IS NULL
             AND e.kind IN ('movie','series','artist') AND e.parent_id IS NULL
             AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=e.id))",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if !missing {
        return Ok(false);
    }
    let chosen: Option<String> = sqlx::query_scalar(
        "SELECT g.value FROM entities e JOIN libraries_config g ON g.library_id=e.library_id
           AND g.library_path_id IS NULL AND g.key='metadata_language' WHERE e.id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let language = heya_metadata_client::api::locale(chosen.as_deref()).unwrap_or("en-US");
    let Some(input) = evidence::load(conn, id, Some(language)).await? else {
        return Ok(false);
    };
    if input.ids.is_empty() && input.query.is_none() {
        return Ok(false);
    }
    let inserted = sqlx::query(
        "INSERT INTO entity_metadata(entity_id,language,evidence_fingerprint,next_retry_at)
         VALUES($1,$2,$3,now()) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(&input.language)
    .bind(fingerprint(&input)?)
    .execute(conn)
    .await?;
    Ok(inserted.rows_affected() == 1)
}

/// The admin caller writes its audit row in the same transaction.
pub(crate) async fn retry_in(
    conn: &mut PgConnection,
    id: Uuid,
    replacement: Option<Uuid>,
) -> sqlx::Result<bool> {
    let replacement = replacement
        .filter(|id| !id.is_nil())
        .map(|id| format!("entity:{id}"));
    let result = sqlx::query("UPDATE entity_metadata m SET match_state='queued',review_choice_key=$2,
        last_error=NULL,next_retry_at=now(),attempts=0,
        dismissed_fingerprint=CASE WHEN m.dismissed_fingerprint='undone' THEN 'undone' END,
        lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=$3
        FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
           AND c.key='metadata_lookups' AND c.value='true'
        WHERE e.id=$1 AND m.entity_id=e.id AND e.available AND m.match_state NOT IN ('queued','pending')")
        .bind(id).bind(replacement).bind(Uuid::now_v7()).execute(conn).await?;
    Ok(result.rows_affected() != 0)
}

pub async fn select(pool: &PgPool, item: &str, selected: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    ensure!(
        select_in(&mut tx, item, selected).await?,
        "not a pending choice for this entity"
    );
    tx.commit().await?;
    Ok(())
}

/// Record the requested choice. The worker verifies it against the current reviewed result.
pub(crate) async fn select_in(tx: &mut Tx<'_>, item: &str, selected: Uuid) -> sqlx::Result<bool> {
    let Ok(id) = Uuid::parse_str(item) else {
        return Ok(false);
    };
    if selected.is_nil() {
        return Ok(false);
    }
    let result = sqlx::query(
        "UPDATE entity_metadata SET match_state='queued',review_choice_key=$2,
        next_retry_at=now(),last_error=NULL,attempts=0,
        dismissed_fingerprint=CASE WHEN dismissed_fingerprint='undone' THEN 'undone' END,
        refresh_request_key=NULL,lookup_retry_key=$3
        WHERE entity_id=$1 AND match_state='needs_review' AND lookup_request_key IS NOT NULL",
    )
    .bind(id)
    .bind(format!("select:{selected}"))
    .bind(Uuid::now_v7())
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected() != 0)
}

/// Queue the record that an administrator picked for an item, unless the item
/// already has it.
pub(crate) async fn pin(conn: &mut PgConnection, id: Uuid, provider: Uuid) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "INSERT INTO entity_metadata AS m(entity_id,match_state,review_choice_key,lookup_retry_key,next_retry_at)
         VALUES ($1,'queued',$2,$3,now()) ON CONFLICT(entity_id) DO UPDATE SET
            match_state='queued',review_choice_key=$2,lookup_retry_key=$3,next_retry_at=now(),
            attempts=0,last_error=NULL,lookup_request_key=NULL,refresh_request_key=NULL,
            dismissed_fingerprint=CASE WHEN m.dismissed_fingerprint='undone' THEN 'undone' END
         WHERE m.provider_entity_key IS DISTINCT FROM $4",
    )
    .bind(id)
    .bind(format!("entity:{provider}"))
    .bind(Uuid::now_v7())
    .bind(provider)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() != 0)
}

/// Songs, albums, artists or series whose lookups run at once.
const LOOKUPS: usize = 32;

// Two minutes. Credits and release cuts differ by less.
const RUNTIME_TOLERANCE_MS: i64 = 120_000;

/// Whether a local length agrees with the runtime of a film.
pub(crate) fn same_runtime(duration_ms: i64, minutes: i32) -> bool {
    minutes > 0 && (i64::from(minutes) * 60_000 - duration_ms).abs() <= RUNTIME_TOLERANCE_MS
}

/// A movie without a year in its name matches by itself only when one film
/// has exactly that title and its runtime agrees with the file.
async fn lone_film(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    wanted: &Discovery,
    candidates: &[Hit],
    cache: &mut hierarchy::EditionCache,
) -> Result<Proof> {
    use heya_metadata_client::{
        Read,
        api::{Detail, Search},
    };
    let Some(title) = wanted.query.as_deref() else {
        return Ok(Proof::No);
    };
    // Publication can run before the file has been inspected.
    let Some(duration) = wanted.hints.as_ref().and_then(|h| h.duration_ms) else {
        return Ok(Proof::Waiting);
    };
    let name = evidence::name_key(title);
    let mut hits = match client
        .search(&Search {
            q: title.to_owned(),
            kind: Some("movie".into()),
            limit: Some(50),
            ..Default::default()
        })
        .await
    {
        Ok(hits) => hits,
        Err(error) if work::transient(&error) => return Ok(Proof::Waiting),
        Err(_) => return Ok(Proof::No),
    };
    hits.extend_from_slice(candidates);
    let same: std::collections::BTreeSet<Option<Uuid>> = hits
        .iter()
        .filter(|hit| hit.kind == "movie" && evidence::name_key(&hit.title) == name)
        .map(|hit| hit.id)
        .collect();
    let (1, Some(Some(id))) = (same.len(), same.first().copied()) else {
        return Ok(Proof::No);
    };
    let edition = match client.record(id, wanted.language.as_deref(), None).await {
        Ok(Read::Found { value, .. }) => value,
        Ok(Read::Pending(_)) => return Ok(Proof::Waiting),
        Err(error) if work::transient(&error) => return Ok(Proof::Waiting),
        _ => return Ok(Proof::No),
    };
    let Detail::Movie(film) = &edition.record.detail else {
        return Ok(Proof::No);
    };
    if !film
        .runtime
        .is_some_and(|minutes| same_runtime(duration, minutes))
    {
        return Ok(Proof::No);
    }
    let mut wanted = wanted.clone();
    wanted.year = evidence::year(edition.record.date.as_deref());
    if wanted.year.is_none() {
        return Ok(Proof::No);
    }
    snapshots::confirm_title(pool, client, job, id, &wanted, cache).await
}

pub(crate) fn review_client() -> Result<Client> {
    super::service::required()
}

/// Search saved records only. Browsing options never starts a replacement or provider job.
pub(crate) async fn review_search(
    pool: &PgPool,
    id: Uuid,
    q: String,
    series: Option<&str>,
) -> Result<Vec<(Hit, Option<String>)>> {
    use heya_metadata_client::api::{CatalogBulk, Search};
    let Some(input) = evidence::load(&mut *pool.acquire().await?, id, None).await? else {
        return Ok(Vec::new());
    };
    let kind = input.kind;
    let nested = matches!(
        kind.as_str(),
        "season" | "episode" | "anime_season" | "anime_episode"
    );
    if nested && series.is_none() {
        return Ok(Vec::new());
    }
    let client = review_client()?;
    let mut hits = client
        .search(&Search {
            q,
            kind: Some(kind.clone()),
            limit: Some(20),
            ..Default::default()
        })
        .await?;
    let mut seen = std::collections::BTreeSet::new();
    hits.retain(|hit| hit.kind == kind && hit.id.is_some_and(|id| !id.is_nil() && seen.insert(id)));
    if !nested || hits.is_empty() {
        return Ok(hits.into_iter().map(|hit| (hit, None)).collect());
    }
    // Titles like “Pilot” occur in many series. Only present verified slots
    // in the matched show, including episodes numbered differently on disk.
    let page = client
        .bulk(&CatalogBulk {
            ids: hits.iter().filter_map(|hit| hit.id).collect(),
            depth: 0,
            language: None,
            queue_missing: false,
        })
        .await?;
    let mut slots = std::collections::BTreeMap::new();
    for item in page.items {
        let record = item.edition.record;
        if let Some((root, slot)) = record.ids.get("tmdb_order").and_then(|v| v.split_once('/'))
            && Some(root) == series
        {
            slots.insert(record.id, slot.to_owned());
        }
    }
    Ok(hits
        .into_iter()
        .filter_map(|hit| {
            let slot = slots.remove(&hit.id?)?;
            Some((hit, Some(slot)))
        })
        .collect())
}

pub(crate) async fn review_candidates(pool: &PgPool, id: Uuid) -> Result<Vec<Hit>> {
    let Some(receipt) = sqlx::query_scalar::<_, Uuid>(
        "SELECT m.lookup_request_key FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         WHERE m.entity_id=$1 AND m.match_state='needs_review' AND e.available AND m.lookup_request_key IS NOT NULL",
    ).bind(id).fetch_optional(pool).await? else { return Ok(Vec::new()); };
    let result = match super::acoustid::answer(pool, &review_client()?, receipt).await {
        Ok(result) => result,
        Err(Error::Service {
            status: 404 | 410, ..
        }) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    ensure!(result.request_id == receipt, "mismatched metadata receipt");
    if !matches!(result.state, LookupState::NeedsSelection) {
        return Ok(Vec::new());
    }
    let still_reviewing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM entity_metadata m
        JOIN entities e ON e.id=m.entity_id AND e.available JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
        WHERE m.entity_id=$1 AND m.match_state='needs_review' AND m.lookup_request_key=$2)")
        .bind(id).bind(receipt).fetch_one(pool).await?;
    Ok(if still_reviewing {
        result.candidates
    } else {
        Vec::new()
    })
}

#[derive(sqlx::FromRow)]
struct Cached {
    match_state: String,
    provider_entity_key: Option<Uuid>,
    language: Option<String>,
    document_key: Option<String>,
    attempts: i32,
    next_retry_at: Option<crate::Timestamp>,
    last_error: Option<String>,
    review_choice_key: Option<String>,
    lookup_request_key: Option<Uuid>,
}

pub async fn cached(pool: &PgPool, item: &str) -> Result<Value> {
    let id = Uuid::parse_str(item).context("expected a local entity UUID")?;
    let row: Cached = sqlx::query_as(
        "SELECT m.match_state,m.provider_entity_key,m.language,m.document_key,m.attempts,
               m.next_retry_at,m.last_error,m.review_choice_key,m.lookup_request_key
            FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL WHERE m.entity_id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .context("unknown local entity")?;
    let overrides: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value FROM entity_overrides WHERE entity_id=$1 ORDER BY key")
            .bind(id)
            .fetch_all(pool)
            .await?;
    let edits = overrides
        .into_iter()
        .map(|(key, value)| {
            let value = if key == "year" {
                value.parse::<i32>().map_or(Value::from(value), Value::from)
            } else {
                Value::from(value)
            };
            (key, value)
        })
        .collect::<serde_json::Map<_, _>>();
    let snapshot = match row.document_key {
        Some(key) => documents::document(&key).await?,
        None => Value::Null,
    };
    let refresh = row.match_state == "ready";
    let wire_state = match row.match_state.as_str() {
        "needs_review" => "needs_selection",
        state => state,
    };
    Ok(
        json!({"local_id":id,"intent":row.review_choice_key,"state":wire_state,"request_id":row.lookup_request_key,
        "outcome":Value::Null,"attempts":row.attempts,"due":row.next_retry_at,"entity_id":row.provider_entity_key,
        "language":row.language,"error_code":row.last_error,"local_edits":edits,
        "refresh_pending":refresh && row.next_retry_at.is_some(),
        "refresh_error":refresh.then_some(row.last_error).flatten(),"snapshot":snapshot}),
    )
}

fn input(job: &Job, evidence: Discovery, selected: Option<(Uuid, bool)>) -> Result<Lookup> {
    let mut lookup = Lookup {
        key: Uuid::nil(),
        evidence,
        sections: Vec::new(),
        candidate: None,
        entity_id: None,
    };
    if let Some((selected, private)) = selected {
        lookup.evidence = Discovery {
            kind: lookup.evidence.kind,
            language: lookup.evidence.language,
            ..Default::default()
        };
        if private {
            lookup.candidate = Some(selected)
        } else {
            lookup.entity_id = Some(selected)
        }
    }
    let mut digest = Sha256::new();
    digest.update(b"heya:entity-metadata-lookup:v1");
    digest.update(job.id.as_bytes());
    digest.update(job.lookup_retry_key.unwrap_or_default().as_bytes());
    digest.update(serde_json::to_vec(&lookup)?);
    let hash = digest.finalize();
    let mut name = [0; 16];
    name.copy_from_slice(&hash[..16]);
    lookup.key = uuid::Builder::from_custom_bytes(name).into_uuid();
    Ok(lookup)
}

fn candidate<'a>(result: &'a LookupResult, id: Uuid, kind: &str) -> Option<&'a Hit> {
    if !matches!(result.state, LookupState::NeedsSelection) {
        return None;
    }
    result
        .candidates
        .iter()
        // A store release can be the record of an album.
        .find(|hit| {
            (hit.kind == kind || (kind == "release_group" && hit.kind == "release"))
                && hit.candidate.or(hit.id) == Some(id)
        })
}

fn choice(job: &Job) -> Option<(&str, Uuid)> {
    let (mode, key) = job.review_choice_key.as_deref()?.split_once(':')?;
    // A matching rule's choice is looked up like a person's.
    let mode = if mode == "rule" { "select" } else { mode };
    Some((mode, Uuid::parse_str(key).ok()?))
}

/// The fingerprint of one version of a file, as AcoustID takes it.
pub(super) struct Sound {
    pub(super) stamp: String,
    pub(super) seconds: i64,
    pub(super) fingerprint: String,
}

pub(super) async fn sound(pool: &PgPool, track: Uuid, file: Uuid) -> Result<Option<Sound>> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rusty_chromaprint::{Configuration, FingerprintCompressor};
    let row = sqlx::query_as::<_, (i64, Vec<u8>, String)>(
        "SELECT e.duration_ms,a.fingerprint,f.content_stamp
         FROM entities e JOIN entity_files ef ON e.id=ef.entity_id
         JOIN library_files f ON f.id=ef.file_id JOIN sonic_analysis a ON a.file_id=f.id
         WHERE e.id=$1 AND f.id=$2 AND e.available AND e.kind='track' AND f.status='ok'
           AND NOT f.rescan_needed AND e.duration_ms BETWEEN 1000 AND 86400000
           AND octet_length(a.fingerprint) BETWEEN 64 AND 65536",
    )
    .bind(track)
    .bind(file)
    .fetch_optional(pool)
    .await?;
    let Some((millis, raw, stamp)) = row else {
        return Ok(None);
    };
    let (words, tail) = raw.as_chunks::<4>();
    if !tail.is_empty() {
        return Ok(None);
    }
    let words: Vec<_> = words.iter().copied().map(u32::from_le_bytes).collect();
    let config = Configuration::preset_test2();
    let packed = FingerprintCompressor::from(&config).compress(&words);
    let fingerprint = URL_SAFE_NO_PAD.encode(packed);
    Ok((16..=65536).contains(&fingerprint.len()).then(|| Sound {
        stamp,
        seconds: (millis + 500) / 1000,
        fingerprint,
    }))
}

/// How long a track list is used in later passes. An album is matched song by
/// song over many passes, and reading its list each time is most of the reads.
const LIST_AGE: std::time::Duration = std::time::Duration::from_secs(600);
/// Lists kept at most.
const LISTS: usize = 1024;

/// An album, the document it is matched to and its tagged release.
type ListKey = (Uuid, String, Option<String>);
/// The tracks of an album's editions, one list each and all in one.
type List = std::sync::Arc<(Vec<Links>, Links)>;
type Links = Vec<heya_metadata_client::api::Link>;

/// Track lists of matched albums.
#[derive(Default)]
pub(super) struct TrackLists(
    std::sync::Mutex<std::collections::HashMap<ListKey, (std::time::Instant, List)>>,
);

impl TrackLists {
    pub(super) fn clear(&self) {
        if let Ok(mut map) = self.0.lock() {
            map.clear();
        }
    }

    /// Before a pass: forget old lists, and those that could not be read, so
    /// that they are read again.
    fn prune(&self) {
        if let Ok(mut map) = self.0.lock() {
            map.retain(|_, (read, links)| !links.1.is_empty() && read.elapsed() < LIST_AGE);
            if map.len() > LISTS {
                map.clear();
            }
        }
    }

    /// The recording of a queued song that needs no lookup of its own.
    async fn answer(
        &self,
        pool: &PgPool,
        client: &Client,
        job: &Job,
        evidence: &Discovery,
    ) -> Result<Option<Uuid>> {
        let ids = &evidence.ids;
        // A store ID or recording code names its own song.
        let named = ["apple", "deezer", "isrc"]
            .iter()
            .any(|key| ids.contains_key(*key));
        if job.match_state != "queued"
            || choice(job).is_some()
            || evidence.kind != "recording"
            || (named && !ids.contains_key("musicbrainz"))
        {
            return Ok(None);
        }
        self.recording(pool, client, job.id, ids).await
    }

    /// The recording on the song's album that its tags name, or that only its
    /// title and length can be. A list that cannot be read leaves the song to
    /// its own lookup.
    async fn recording(
        &self,
        pool: &PgPool,
        client: &Client,
        song: Uuid,
        ids: &heya_metadata_client::api::Claims,
    ) -> Result<Option<Uuid>> {
        let album: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT t.parent_id,m.document_key,(SELECT d.value FROM entities_details d
                 WHERE d.entity_id=t.parent_id AND d.key='musicbrainz_release' AND d.ordinal<$2
                 ORDER BY d.ordinal LIMIT 1)
             FROM entities t JOIN entity_metadata m ON m.entity_id=t.parent_id
             WHERE t.id=$1 AND t.kind='track' AND m.match_state='ready'
               AND m.document_key IS NOT NULL",
        )
        .bind(song)
        .bind(super::writer::PROVIDER_ORDINAL)
        .fetch_optional(pool)
        .await?;
        let Some((album, document, release)) = album else {
            return Ok(None);
        };
        let key = (album, document.clone(), release.clone());
        let known = self
            .0
            .lock()
            .ok()
            .and_then(|map| map.get(&key).map(|(_, links)| links.clone()));
        let links = match known {
            Some(links) => links,
            None => {
                let read =
                    hierarchy::track_list(pool, client, album, &document, release.as_deref()).await;
                let editions = read.unwrap_or_default();
                let all = editions.concat();
                let links = std::sync::Arc::new((editions, all));
                if let Ok(mut map) = self.0.lock() {
                    map.insert(key, (std::time::Instant::now(), links.clone()));
                }
                links
            }
        };
        if ids.contains_key("musicbrainz") {
            return Ok(hierarchy::listed_recording(ids, &links.1));
        }
        listed::unasked(pool, song, &links.1, &links.0).await
    }
}

/// Artists, albums and videos taken for one pass.
const PARENT_BATCH: i64 = 192;
/// Then the pass starts no more of them. One slow answer holds up only its own
/// place, and the songs of settled albums get their turn soon.
const PARENT_TIME: std::time::Duration = std::time::Duration::from_secs(20);
/// Songs looked up in one pass.
const SONG_BATCH: i64 = 192;
/// Songs compared with the track list of their album in one pass.
const LISTED_BATCH: i64 = 256;
/// Songs one pass looks through at most.
const SEEN: usize = 4_096;
/// Then the pass ends, with songs left for the next one.
const LISTED_TIME: std::time::Duration = std::time::Duration::from_secs(40);
/// Records the service returns for one request.
const RECORDS: usize = 32;

async fn take_listed(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    id: Uuid,
    evidence: &Discovery,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    snapshots::initial(pool, client, job, id, evidence, cache).await?;
    if !evidence.ids.contains_key("musicbrainz") {
        listed::mark(pool, job.id, id, "album_track").await?;
    }
    Ok(())
}

/// Match the songs that their album's track list answers, many records to a
/// request. Returns how many those were, and the songs that need a lookup.
async fn from_lists(
    pool: &PgPool,
    client: &Client,
    cache: &hierarchy::EditionCache,
    lists: &TrackLists,
    jobs: Vec<Job>,
) -> Result<(usize, Vec<Job>)> {
    use futures_util::{StreamExt, TryStreamExt};
    let started = std::time::Instant::now();
    let ids: Vec<Uuid> = jobs.iter().map(|job| job.id).collect();
    let claims = super::storefront::song_claims(pool, &ids).await?;
    let claims = &claims;
    let answers: Vec<_> = futures_util::stream::iter(jobs)
        .map(|job| async move {
            let claimed = claims.get(&job.id).cloned().unwrap_or_default();
            let evidence = evidence::load_with(
                &mut *pool.acquire().await?,
                job.id,
                job.language.as_deref(),
                Some(claimed),
            )
            .await?;
            let id = match &evidence {
                Some(evidence) => lists.answer(pool, client, &job, evidence).await?,
                None => None,
            };
            anyhow::Ok((job, evidence.zip(id)))
        })
        .buffered(LOOKUPS)
        .try_collect()
        .await?;
    let mut rest = Vec::new();
    let mut taken = std::collections::HashSet::new();
    let mut found = std::collections::BTreeMap::<Option<String>, Vec<_>>::new();
    for (job, answer) in answers {
        let Some((evidence, id)) = answer else {
            rest.push(job);
            continue;
        };
        // Whether two songs can share a recording is seen once the first has
        // it. The second stays queued for the next pass.
        if taken.insert(id) {
            let language = heya_metadata_client::api::locale(job.language.as_deref());
            found
                .entry(language.map(str::to_owned))
                .or_default()
                .push((job, evidence, id));
        }
    }
    let mut finished = 0;
    for (language, songs) in found {
        let mut songs = songs.into_iter().peekable();
        while songs.peek().is_some() && started.elapsed() < LISTED_TIME {
            let chunk: Vec<_> = songs.by_ref().take(RECORDS).collect();
            finished += chunk.len();
            let mut batch = cache.fork();
            if let Some(language) = &language {
                let ids = chunk.iter().map(|(_, _, id)| *id).collect();
                batch.prefetch(client, ids, language, 0, false).await;
            }
            let batch = &batch;
            let runs = chunk
                .into_iter()
                .map(|(job, evidence, id)| async move {
                    take_listed(pool, client, &job, id, &evidence, &mut batch.fork()).await
                })
                .collect();
            work::run_groups(runs, LOOKUPS).await?;
        }
    }
    Ok((finished, rest))
}

/// An item that found the queue full waits for those before it, by a guess of
/// how fast a store answers. When places are free and few items are due, the
/// guess was too long: the next ones take their turn now.
async fn bring_forward(pool: &PgPool, places: u32) -> Result<()> {
    if places == 0 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE entity_metadata SET next_retry_at=now() WHERE entity_id IN (
             SELECT next.entity_id FROM unnest(ARRAY['album','track']) k(kind)
             CROSS JOIN LATERAL (
                 SELECT w.entity_id FROM entity_metadata w
                 WHERE w.match_state='queued' AND w.kind=k.kind
                   AND w.next_retry_at>now()+interval '3 minutes'
                   AND w.attempts=0 AND w.last_error IS NULL AND w.lookup_request_key IS NULL
                 ORDER BY w.next_retry_at LIMIT $1) next
             WHERE (SELECT count(*) FROM (SELECT FROM entity_metadata d
                 WHERE d.match_state='queued' AND d.kind=k.kind AND d.next_retry_at<=now()
                   AND EXISTS (SELECT FROM entities e WHERE e.id=d.entity_id AND e.available)
                 LIMIT $1) due)<$1)
           AND match_state='queued'",
    )
    .bind(i64::from(places))
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn submit(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    lists: &TrackLists,
) -> Result<(usize, usize)> {
    lists.prune();
    let mut due = Job::due(pool, "pending", 32).await?;
    // The client paces lookups by the service's limits. With a full queue it
    // still asks for what the service can answer without a provider.
    // Songs are many and can be slow, so they use only part of the queue.
    let share = i64::from(client.queue_limit().await.unwrap_or(SONG_BATCH as u32)) * 3 / 5;
    let tracks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
        SELECT FROM entity_metadata WHERE match_state='pending' AND kind='track' LIMIT $1) active",
    )
    .bind(share)
    .fetch_one(pool)
    .await?;
    let places = client.lookup_places().await;
    bring_forward(pool, places).await?;
    let found = Job::due_in_lane(pool, "queued", PARENT_BATCH, Lane::Parent).await?;
    // Most lookups are answered at once and never use a place in the queue.
    // Songs that wait for a slow store hold no place, so free ones count too.
    let songs = if tracks < share || i64::from(places) > share / 2 {
        SONG_BATCH
    } else {
        0
    };
    due.extend(found);
    let waiting = Job::due_in_lane(pool, "queued", LISTED_BATCH, Lane::Track).await?;
    // The service refuses further lookups for now, so no group asks again.
    let stop = AtomicBool::new(false);
    // There is no place left, so queued items wait for the next pass.
    let full = AtomicBool::new(false);
    let submitted = AtomicUsize::new(0);
    let finished = AtomicUsize::new(0);
    let from_list = AtomicUsize::new(0);
    let cache = &*cache;
    let started = std::time::Instant::now();
    let (stop, full, submitted, finished) = (&stop, &full, &submitted, &finished);
    let run = |jobs: Vec<Job>, ask: Ask| async move {
        let placeless = std::sync::Mutex::new(Vec::new());
        let deferred = &placeless;
        let runs = work::families(pool, jobs, |job| job.id)
            .await?
            .into_iter()
            .map(|group| {
                let mut cache = cache.fork();
                async move {
                    for job in group {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let late = ask == Ask::Parents && started.elapsed() >= PARENT_TIME;
                        let full_now = ask != Ask::KnownSongs && full.load(Ordering::Relaxed);
                        if job.match_state == "queued" && (late || full_now) {
                            continue;
                        }
                        let id = job.id;
                        crate::http::give_way().await;
                        let step =
                            Box::pin(submit_one(pool, client, &mut cache, lists, job, ask)).await?;
                        if step.needs_place {
                            deferred
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(id);
                        }
                        full.fetch_or(step.full, Ordering::Relaxed);
                        submitted.fetch_add(step.submitted, Ordering::Relaxed);
                        finished.fetch_add(step.finished, Ordering::Relaxed);
                        stop.fetch_or(step.stop, Ordering::Relaxed);
                    }
                    Ok(())
                }
            })
            .collect();
        let done = work::run_groups(runs, LOOKUPS).await;
        let placeless = std::mem::take(
            &mut *placeless
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // Before the next batch is read, or it would hold these again.
        wait_for_places(pool, &placeless).await?;
        done
    };
    // Both ask the same service. Artists and albums only go on beside the
    // songs when these run low, since settled albums are what feeds them.
    let feed = waiting.len() < LISTED_BATCH as usize;
    let songs_done = AtomicBool::new(false);
    let parents_done = AtomicBool::new(false);
    let (looked_up, listed) = tokio::join!(
        async {
            let mut due = due;
            loop {
                let none = due.is_empty();
                let done = run(due, Ask::Parents).await;
                parents_done.store(true, Ordering::Relaxed);
                done?;
                let refused = stop.load(Ordering::Relaxed) || full.load(Ordering::Relaxed);
                let late = started.elapsed() >= PARENT_TIME;
                if none || refused || late || !feed || songs_done.load(Ordering::Relaxed) {
                    return anyhow::Ok(());
                }
                due = Job::due_in_lane(pool, "queued", PARENT_BATCH, Lane::Parent).await?;
            }
        },
        async {
            // Songs that a track list answers do not wait for the lookups of
            // others.
            let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let listing = async {
                let (mut waiting, mut songs) = (waiting, songs as usize);
                let mut seen = std::collections::HashSet::new();
                loop {
                    seen.extend(waiting.iter().map(|job| job.id));
                    let (count, mut rest) = from_lists(pool, client, cache, lists, waiting).await?;
                    finished.fetch_add(count, Ordering::Relaxed);
                    from_list.fetch_add(count, Ordering::Relaxed);
                    // Without a place, the service still answers most songs from
                    // what it holds. The others wait behind the rest.
                    let known = rest.split_off(songs.min(rest.len()));
                    songs -= rest.len();
                    if !rest.is_empty() {
                        let _ = ask.send((rest, Ask::Songs));
                    }
                    if !known.is_empty() {
                        let _ = ask.send((known, Ask::KnownSongs));
                    }
                    if parents_done.load(Ordering::Relaxed) || seen.len() >= SEEN {
                        break;
                    }
                    // Songs that are asked for now stay in front.
                    let next = LISTED_BATCH + seen.len() as i64;
                    waiting = Job::due_in_lane(pool, "queued", next, Lane::Track).await?;
                    waiting.retain(|job| !seen.contains(&job.id));
                    if waiting.is_empty() {
                        break;
                    }
                }
                drop(ask);
                anyhow::Ok(seen.len())
            };
            let asking = async {
                while let Some((songs, ask)) = asked.recv().await {
                    run(songs, ask).await?;
                }
                anyhow::Ok(())
            };
            let done = tokio::try_join!(listing, asking).map(|(seen, ())| {
                tracing::debug!(
                    seen,
                    listed = from_list.load(Ordering::Relaxed),
                    "went through the songs"
                );
            });
            songs_done.store(true, Ordering::Relaxed);
            done
        }
    );
    looked_up?;
    listed?;
    Ok((
        submitted.load(Ordering::Relaxed),
        finished.load(Ordering::Relaxed),
    ))
}

/// What a batch of lookups may take.
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    /// Artists, albums and video, for a part of the pass.
    Parents,
    Songs,
    /// Songs beyond their share of the queue: only what needs no provider.
    KnownSongs,
}

#[derive(Default)]
struct Step {
    submitted: usize,
    finished: usize,
    stop: bool,
    full: bool,
    needs_place: bool,
}

/// A store answers about two items a second. Thousands that all came back
/// every few minutes would take the turns of those that need no store, so each
/// one waits for those before it.
async fn wait_for_places(pool: &PgPool, items: &[Uuid]) -> sqlx::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "WITH items AS (
             SELECT m.entity_id,m.kind,row_number() OVER (PARTITION BY m.kind ORDER BY u.n) AS place
             FROM unnest($1::uuid[]) WITH ORDINALITY u(id,n)
             JOIN entity_metadata m ON m.entity_id=u.id AND m.match_state='queued'),
         ahead AS (
             SELECT k.kind,(SELECT count(*) FROM entity_metadata w
                 WHERE w.match_state='queued' AND w.kind=k.kind AND w.next_retry_at>now()) AS waiting
             FROM (SELECT DISTINCT kind FROM items) k)
         UPDATE entity_metadata m SET next_retry_at=now()+greatest(interval '5 minutes',
             least(interval '6 hours',interval '0.5 seconds'*(a.waiting+i.place-1)))
         FROM items i JOIN ahead a USING(kind)
         WHERE m.entity_id=i.entity_id AND m.match_state='queued'",
    )
    .bind(items)
    .execute(pool)
    .await?;
    Ok(())
}

async fn submit_one(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    lists: &TrackLists,
    mut job: Job,
    ask: Ask,
) -> Result<Step> {
    let mut step = Step::default();
    if job.match_state == "pending"
        && let Some(receipt) = job.lookup_request_key
    {
        match super::acoustid::answer(pool, client, receipt).await {
            Ok(result) if result.request_id == receipt => {
                let complete = !matches!(result.state, LookupState::Pending);
                Box::pin(outcome(pool, client, &job, &result, cache)).await?;
                step.finished += usize::from(complete);
            }
            Ok(_) => work::failure(pool, &job, "invalid_response", false).await?,
            Err(Error::Service {
                status: 404 | 410, ..
            }) => search_again(pool, &job).await?,
            Err(error) => {
                work::failure(pool, &job, work::code(&error), work::transient(&error)).await?
            }
        }
        return Ok(step);
    }
    let Some(mut evidence) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        terminal(pool, &job, "no_match", Some("missing_lookup_evidence")).await?;
        return Ok(step);
    };
    // A song on the track list of its matched album needs no lookup of its
    // own. It is read and checked like the answer to one.
    if let Some(id) = lists.answer(pool, client, &job, &evidence).await? {
        take_listed(pool, client, &job, id, &evidence, cache).await?;
        step.finished += 1;
        return Ok(step);
    }
    let selection = match choice(&job) {
        Some(("entity", id)) => {
            // A record that is only named by another one, such as a
            // credited artist, can be selected once it has been read.
            match client.record(id, None, None).await {
                Ok(Read::Pending(_)) => {
                    work::failure(pool, &job, "record_pending", true).await?;
                    return Ok(step);
                }
                // A store release can be the record of an album.
                Ok(Read::Found { value, .. })
                    if evidence.kind == "release_group"
                        && matches!(value.record.detail, Detail::Release(_)) =>
                {
                    evidence.kind = "release".into();
                }
                _ => {}
            }
            Some((id, false))
        }
        Some(("select", id)) => {
            let Some(receipt) = job.lookup_request_key else {
                search_again(pool, &job).await?;
                return Ok(step);
            };
            match super::acoustid::answer(pool, client, receipt).await {
                Ok(result) if result.request_id == receipt => {
                    match candidate(&result, id, &evidence.kind) {
                        Some(hit) => {
                            let token = hit.candidate.is_some();
                            if evidence.kind == "release_group" && hit.kind == "release" {
                                evidence.kind = "release".into();
                            }
                            Some((id, token))
                        }
                        None => {
                            terminal(pool, &job, "needs_review", Some("candidate_not_found"))
                                .await?;
                            return Ok(step);
                        }
                    }
                }
                Ok(_) => {
                    work::failure(pool, &job, "invalid_response", false).await?;
                    return Ok(step);
                }
                Err(Error::Service {
                    status: 404 | 410, ..
                }) => {
                    search_again(pool, &job).await?;
                    return Ok(step);
                }
                Err(error) => {
                    work::failure(pool, &job, work::code(&error), work::transient(&error)).await?;
                    return Ok(step);
                }
            }
        }
        _ => None,
    };
    if choice(&job).is_none() && evidence.query.is_none() && evidence.ids.is_empty() {
        terminal(pool, &job, "no_match", Some("missing_lookup_evidence")).await?;
        return Ok(step);
    }
    if choice(&job).is_none()
        && evidence.kind == "recording"
        && evidence.ids.contains_key("musicbrainz")
    {
        let edition: Option<String> = sqlx::query_scalar(
            "SELECT min(d.value) FROM entities track
                 JOIN entities_details d ON d.entity_id=track.parent_id
                 WHERE track.id=$1 AND d.key='musicbrainz_release' AND d.ordinal<$2
                 HAVING count(DISTINCT d.value)=1",
        )
        .bind(job.id)
        .bind(super::writer::PROVIDER_ORDINAL)
        .fetch_optional(pool)
        .await?;
        if let Some(id) = edition.as_deref().and_then(evidence::tag_mbid) {
            cache.prime_release(client, id).await;
        }
    }
    let submission = if let Some(("fingerprint", file)) = choice(&job) {
        let Some(sound) = sound(pool, job.id, file).await? else {
            terminal(pool, &job, "failed", Some("fingerprint_unavailable")).await?;
            return Ok(step);
        };
        match super::acoustid::ask(pool, file, &sound).await? {
            Ok(result) => Ok(Submission::Complete(result)),
            // AcoustID says nothing about the queue of the metadata service.
            Err(error) => {
                work::failure(pool, &job, work::code(&error), work::transient(&error)).await?;
                return Ok(step);
            }
        }
    } else {
        let request = input(&job, evidence, selection)?;
        if ask == Ask::KnownSongs {
            client.lookup_known(&request).await
        } else {
            client.lookup(&request).await
        }
    };
    // The item needs a provider and the queue is full. That is not an attempt.
    // Look at others meanwhile.
    if matches!(&submission, Err(Error::Service { code, .. }) if code == "needs_place") {
        step.needs_place = true;
        return Ok(step);
    }
    // A refusal is not an attempt either. The item stays as it is.
    if matches!(submission, Err(Error::Service { status: 429, .. })) {
        step.full = true;
        return Ok(step);
    }
    step.submitted += 1;
    match submission {
        Ok(Submission::Pending(receipt)) => {
            let first = fallback(&job).0;
            save_receipt(
                pool,
                &mut job,
                receipt.id,
                receipt.retry_after.as_secs_f64().clamp(first, 3600.0),
            )
            .await?;
        }
        Ok(Submission::Complete(result)) if !result.request_id.is_nil() => {
            if save_receipt(pool, &mut job, result.request_id, 0.0).await? {
                Box::pin(outcome(pool, client, &job, &result, cache)).await?;
                step.finished += 1;
            }
        }
        Ok(Submission::Complete(_)) => work::failure(pool, &job, "invalid_response", false).await?,
        Err(error) => {
            let temporary = work::transient(&error);
            let code = work::code(&error);
            work::failure(pool, &job, code, temporary).await?;
            // One paused provider does not hold up lookups at the others.
            if temporary && code != "provider_paused" {
                step.stop = true;
            }
        }
    }
    Ok(step)
}

/// Retry individual lookups less often than the batched polls. Check
/// matches chosen by a person sooner.
fn fallback(job: &Job) -> (f64, f64) {
    if choice(job).is_some() {
        (120.0, 120.0)
    } else {
        (600.0, 600.0)
    }
}

async fn save_receipt(pool: &PgPool, job: &mut Job, receipt: Uuid, delay: f64) -> Result<bool> {
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(false);
    }
    job.version = sqlx::query_scalar("UPDATE entity_metadata SET match_state='pending',lookup_request_key=$2,
        next_retry_at=now()+make_interval(secs=>$3),
        last_error=CASE WHEN last_error=$4 THEN last_error END WHERE entity_id=$1 RETURNING xmin::text")
        .bind(job.id).bind(receipt).bind(delay).bind(evidence::STORE_ID_GONE)
        .fetch_one(&mut *tx).await?;
    tx.commit().await?;
    job.match_state = "pending".to_owned();
    job.lookup_request_key = Some(receipt);
    Ok(true)
}

/// An expired receipt cannot be recovered by polling it again. Reuse
/// the local evidence, even when the previous scan had exhausted its retries.
pub(super) async fn forgotten(pool: &PgPool, receipt: Uuid) -> Result<()> {
    for job in Job::for_receipt(pool, receipt).await? {
        search_again(pool, &job).await?;
    }
    Ok(())
}

pub(super) async fn completed(
    pool: &PgPool,
    client: &Client,
    results: &[LookupResult],
    cache: &mut hierarchy::EditionCache,
) -> Result<usize> {
    let mut rows = Vec::new();
    for result in results {
        ensure!(
            !result.request_id.is_nil() && !matches!(result.state, LookupState::Pending),
            "invalid metadata completion"
        );
        let jobs = Job::for_receipt(pool, result.request_id).await?;
        rows.extend(jobs.into_iter().map(|job| (job, result)));
    }
    let count = rows.len();
    let runs = work::families(pool, rows, |(job, _)| job.id)
        .await?
        .into_iter()
        .map(|group| {
            let mut cache = cache.fork();
            async move {
                for (job, result) in group {
                    crate::http::give_way().await;
                    Box::pin(outcome(pool, client, &job, result, &mut cache)).await?;
                }
                Ok(())
            }
        })
        .collect();
    work::run_groups(runs, LOOKUPS).await?;
    Ok(count)
}

async fn outcome(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    result: &LookupResult,
    cache: &mut hierarchy::EditionCache,
) -> Result<()> {
    if let Some(("fingerprint", file)) = choice(job) {
        super::acoustic::asked(pool, file, &result.state).await?;
    }
    match result.state {
        LookupState::Ready
            if result.entity_id.is_some_and(|id| !id.is_nil())
                && result.error_code.is_none()
                && choice(job)
                    .is_none_or(|(mode, id)| mode != "entity" || result.entity_id == Some(id)) =>
        {
            let evidence =
                evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref())
                    .await?;
            let Some(mut evidence) = evidence else {
                terminal(pool, job, "no_match", Some("missing_lookup_evidence")).await?;
                return Ok(());
            };
            // An acoustic lookup is evidence, not an explicit override of file IDs.
            if matches!(choice(job), Some(("entity" | "select", _))) {
                evidence.ids.clear();
            }
            let target = result.entity_id.context("missing result entity")?;
            Box::pin(snapshots::initial(
                pool, client, job, target, &evidence, cache,
            ))
            .await?;
        }
        LookupState::Pending => {
            if job.attempts >= 12 {
                work::failure(pool, job, "receipt_timeout", false).await?;
                return Ok(());
            }
            let mut tx = pool.begin().await?;
            if job.lock(&mut tx).await? {
                sqlx::query(
                    "UPDATE entity_metadata SET attempts=attempts+1,
                    next_retry_at=now()+make_interval(secs=>least(1800,$2*(1<<least(attempts,4))))
                    WHERE entity_id=$1",
                )
                .bind(job.id)
                .bind(fallback(job).1)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
        }
        LookupState::NeedsSelection if !result.candidates.is_empty() => {
            if let [hit] = result.candidates.as_slice()
                && matches!(hit.kind.as_str(), "tv" | "anime")
                && hit.candidate.is_none()
                && let Some(id) = hit.id.filter(|id| !id.is_nil())
                && result.error_code.is_none()
                && job.provider.is_none()
                && job.document_key.is_none()
                && job.review_choice_key.is_none()
                && snapshots::confirm_series(pool, client, job, id, &hit.kind, cache).await?
            {
                return Ok(());
            }
            if result.error_code.is_none()
                && job.provider.is_none()
                && job.document_key.is_none()
                && job.review_choice_key.is_none()
                && result.candidates.iter().any(|hit| hit.kind == "artist")
            {
                // Search can return unrelated names alongside the exact one.
                // Two exact names still require review. The one remaining
                // candidate must also prove a local album through its credits.
                let title: Option<String> = sqlx::query_scalar(
                    "SELECT title FROM entities WHERE id=$1 AND kind='artist' AND available",
                )
                .bind(job.id)
                .fetch_optional(pool)
                .await?;
                if let Some(title) = title {
                    let name = title.trim().to_lowercase();
                    let tagged = evidence::performer(pool, job.id).await?;
                    let mut exact = result.candidates.iter().filter(|hit| {
                        hit.kind == "artist"
                            && match tagged {
                                Some(mbid) => hit.musicbrainz == Some(mbid),
                                None => hit.title.trim().to_lowercase() == name,
                            }
                    });
                    if let Some(hit) = exact.next()
                        && exact.next().is_none()
                        && let (Some(id), Some(mbid)) = (hit.id, hit.musicbrainz)
                    {
                        match snapshots::confirm_artist(pool, client, job, id, mbid, cache).await? {
                            Proof::Bound => return Ok(()),
                            Proof::Waiting if job.attempts < WAITS => return wait(pool, job).await,
                            _ => {}
                        }
                    }
                }
            }
            if result.error_code.is_none()
                && job.provider.is_none()
                && job.document_key.is_none()
                && job.review_choice_key.is_none()
                && let Some(wanted) =
                    evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref())
                        .await?
                && let Some(id) = evidence::same_title(&wanted, &result.candidates)
            {
                match snapshots::confirm_title(pool, client, job, id, &wanted, cache).await? {
                    Proof::Bound => return Ok(()),
                    Proof::Waiting if job.attempts < WAITS => return wait(pool, job).await,
                    _ => {}
                }
            }
            if result.error_code.is_none()
                && job.provider.is_none()
                && job.document_key.is_none()
                && job.review_choice_key.is_none()
                && let Some(wanted) =
                    evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref())
                        .await?
                && wanted.kind == "movie"
                && wanted.year.is_none()
                && wanted.ids.is_empty()
            {
                match lone_film(pool, client, job, &wanted, &result.candidates, cache).await? {
                    Proof::Bound => return Ok(()),
                    Proof::Waiting if job.attempts < WAITS => return wait(pool, job).await,
                    _ => {}
                }
            }
            if result.error_code.is_none()
                && told_by_songs(pool, client, job, &result.candidates, cache).await?
            {
                return Ok(());
            }
            terminal(pool, job, "needs_review", result.error_code.as_deref()).await?;
        }
        LookupState::NoMatch => {
            if result.error_code.is_none() && tagged_id_only(pool, job).await? {
                restart(pool, job, evidence::STORE_ID_GONE).await?;
            } else if result.error_code.is_some()
                || !told_by_songs(pool, client, job, &[], cache).await?
            {
                terminal(pool, job, "no_match", result.error_code.as_deref()).await?
            }
        }
        LookupState::Failed => {
            let error = result.error_code.as_deref().unwrap_or("provider_failed");
            // An upstream lease can expire while a source is waiting in the
            // provider queue. Give an unbound automatic lookup one fresh intent.
            // A second expiry stays visible for review instead of looping.
            let first_expiry = error == "expired"
                && job.provider.is_none()
                && job.document_key.is_none()
                && job.lookup_retry_key.is_none()
                && job.review_choice_key.is_none();
            let temporary = matches!(
                error,
                "queue_full"
                    | "rate_limited"
                    | "provider_timeout"
                    | "service_unavailable"
                    | "identity_conflict"
            );
            if first_expiry || ((temporary || PASSING.contains(&error)) && choice(job).is_none()) {
                restart(pool, job, error).await?;
            } else {
                terminal(pool, job, "failed", Some(error)).await?;
            }
        }
        _ => work::failure(pool, job, "invalid_response", false).await?,
    }
    Ok(())
}

/// Bind an album or song that its name did not settle, when its songs or its
/// length name one record.
/// True when the item needs no verdict yet.
async fn told_by_songs(
    pool: &PgPool,
    client: &Client,
    job: &Job,
    candidates: &[Hit],
    cache: &mut hierarchy::EditionCache,
) -> Result<bool> {
    use super::storefront::ByTracks;
    if job.provider.is_some() || job.document_key.is_some() || job.review_choice_key.is_some() {
        return Ok(false);
    }
    let Some(wanted) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        return Ok(false);
    };
    let found = if wanted.kind == "recording" {
        super::storefront::song_without_notes(client, &wanted, candidates).await
    } else {
        super::storefront::album_by_tracks(client, pool, job.id, &wanted, candidates).await
    };
    let waiting = match found {
        Ok(ByTracks::One(album)) => {
            snapshots::initial(pool, client, job, album, &wanted, cache).await?;
            return Ok(true);
        }
        Ok(ByTracks::Waiting) => true,
        Ok(ByTracks::None) => false,
        Err(error) => match error.downcast_ref::<Error>() {
            Some(error) => work::transient(error),
            None => return Err(error),
        },
    };
    if waiting && job.attempts < WAITS {
        wait(pool, job).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Whether an album or song was asked for by nothing but an ID from its file
/// tags. Stores replace and withdraw records, MusicBrainz merges recordings,
/// and the name can still find the current one.
async fn tagged_id_only(pool: &PgPool, job: &Job) -> Result<bool> {
    if choice(job).is_some() || job.provider.is_some() || job.document_key.is_some() {
        return Ok(false);
    }
    let mut conn = pool.acquire().await?;
    if job.last_error.as_deref() == Some(evidence::STORE_ID_GONE) {
        return Ok(false);
    }
    let saved = evidence::local_details(&mut conn, job.id).await?;
    if saved.contains_key("apple") || saved.contains_key("deezer") {
        return Ok(false);
    }
    Ok(evidence::load(&mut conn, job.id, job.language.as_deref())
        .await?
        .is_some_and(|wanted| {
            matches!(
                wanted.kind.as_str(),
                "release_group" | "release" | "recording"
            )
                && wanted.query.is_some()
                && !wanted.ids.is_empty()
                // The service knows everything that MusicBrainz has.
                && wanted
                    .ids
                    .keys()
                    .all(|key| matches!(key.as_str(), "apple" | "deezer" | "musicbrainz"))
        }))
}

/// Errors that say nothing about the item, only that now was a bad time.
const PASSING: [&str; 3] = ["budget_exhausted", "expired", "rate_limited"];

/// Ask again for as long as it takes, at most six hours apart.
async fn later(pool: &PgPool, job: &Job, error: &str) -> Result<()> {
    let mut tx = pool.begin().await?;
    if job.lock(&mut tx).await? {
        sqlx::query(
            "UPDATE entity_metadata SET match_state='queued',attempts=least(attempts,30)+1,
             last_error=$2,lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=$3,
             next_retry_at=now()+make_interval(
                secs=>least(21600,300*(1<<least(attempts,7))) + floor(random()*300)::int)
             WHERE entity_id=$1",
        )
        .bind(job.id)
        .bind(error)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Reissue a forgotten question from local evidence. A choice already sent
/// to the service was checked against its candidates before it became pending.
/// Replay that item by ID. An unverified choice needs fresh suggestions.
async fn search_again(pool: &PgPool, job: &Job) -> Result<()> {
    let intent = if job.match_state == "pending" {
        match choice(job) {
            Some(("select", id)) => Some(format!("entity:{id}")),
            _ => job.review_choice_key.clone(),
        }
    } else {
        None
    };
    let mut tx = pool.begin().await?;
    if job.lock(&mut tx).await? {
        sqlx::query(
            "UPDATE entity_metadata SET match_state='queued',attempts=0,last_error=NULL,
                review_choice_key=$3,lookup_request_key=NULL,refresh_request_key=NULL,
                lookup_retry_key=$2,next_retry_at=now()
             WHERE entity_id=$1",
        )
        .bind(job.id)
        .bind(Uuid::now_v7())
        .bind(intent)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn restart(pool: &PgPool, job: &Job, error: &str) -> Result<()> {
    if PASSING.contains(&error) && choice(job).is_none() {
        return later(pool, job, error).await;
    }
    // An ID that a store no longer has is not a failure of the item. The
    // search by name is a new one, with all its attempts. It starts only once:
    // the callers look for this mark.
    let afresh = error == evidence::STORE_ID_GONE;
    if choice(job).is_some() || job.attempts >= 6 && !afresh {
        work::failure(pool, job, error, false).await?;
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    if job.lock(&mut tx).await? {
        sqlx::query(
            "UPDATE entity_metadata SET match_state='queued',
            attempts=CASE WHEN $4 THEN 1 ELSE attempts+1 END,last_error=$2,
            lookup_request_key=NULL,refresh_request_key=NULL,lookup_retry_key=$3,
            next_retry_at=now()+make_interval(secs=>greatest(
                CASE WHEN $2 IN ('queue_full','rate_limited') THEN 300
                     WHEN $2='expired' THEN 300 + floor(random()*300)::int ELSE 0 END,
                30*(1<<least(attempts,6))))
            WHERE entity_id=$1",
        )
        .bind(job.id)
        .bind(error)
        .bind(Uuid::now_v7())
        .bind(afresh)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

// Leave the rejected claim visible for review and let the existing parent
// reconciliation try independent disc, slot, credit, duration and ISRC evidence.
// A terminal miss also keeps the same bad tag out of the automatic queue.
pub(super) async fn reject_storefront(pool: &PgPool, job: &Job, reason: &str) -> Result<()> {
    // A store ID can lead to another cut of a song. Its name can still find
    // the right one, which has to fit by title, artist and length.
    let song: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM entities WHERE id=$1 AND kind='track')")
            .bind(job.id)
            .fetch_one(pool)
            .await?;
    if song && job.last_error.as_deref() != Some(evidence::STORE_ID_GONE) {
        return restart(pool, job, evidence::STORE_ID_GONE).await;
    }
    terminal(pool, job, "no_match", Some(reason)).await
}

// A candidate that nobody opened before has no full record yet. Reading it
// started the fetch. Keep the receipt, and with it the candidates for a review.
const WAITS: i32 = 12;
async fn wait(pool: &PgPool, job: &Job) -> Result<()> {
    let mut tx = pool.begin().await?;
    if job.lock(&mut tx).await? {
        sqlx::query(
            "UPDATE entity_metadata SET attempts=attempts+1,
             next_retry_at=now()+make_interval(secs=>least(120,5*(1<<least(attempts,5))))
             WHERE entity_id=$1",
        )
        .bind(job.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// A matched album can lack some of our songs: a remix, a bonus track or
/// another edition. Once it has settled, each gets its own lookup. Not at
/// publication, where a queued row would block the binding through the album.
pub(super) async fn seed_unlisted_songs(pool: &PgPool) {
    loop {
        let seeded = seed_round(pool).await;
        let pause = match seeded {
            Ok(songs) if songs > 0 => 60,
            Ok(_) => 300,
            Err(error) => {
                tracing::warn!(%error, "could not queue the songs that albums lack");
                60
            }
        };
        tokio::time::sleep(std::time::Duration::from_secs(pause)).await;
    }
}

async fn seed_round(pool: &PgPool) -> sqlx::Result<u64> {
    // An album settles for ten minutes before its songs are queued.
    let round = crate::rounds::begin(pool, "unlisted_songs", 1).await?;
    let seeded = sqlx::query(
        "WITH unlisted AS MATERIALIZED (
             SELECT t.id,t.parent_id,t.library_id FROM entities t
             WHERE t.id=ANY($1) AND t.kind='track' AND t.available
               AND NOT EXISTS (SELECT FROM entity_metadata x WHERE x.entity_id=t.id)
         )
         INSERT INTO entity_metadata(entity_id,language,next_retry_at)
         SELECT t.id,m.language,now() FROM unlisted t
         JOIN entity_metadata m ON m.entity_id=t.parent_id AND m.match_state='ready'
           AND m.next_retry_at IS NULL AND m.refreshed_at<=now()-interval '10 minutes'
         JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
         JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
           AND c.key='metadata_lookups' AND c.value='true'
         LIMIT 500 ON CONFLICT(entity_id) DO NOTHING",
    )
    .bind(&round.songs)
    .execute(pool)
    .await?
    .rows_affected();
    // A full batch can have left songs behind.
    if seeded < 500 {
        round.finish(pool).await?;
    }
    Ok(seeded)
}

/// Leave an album for review whose record could not show our tracks. A binding
/// its artist made is taken back, with the songs bound through it, and no
/// artist refresh takes it up again.
pub(super) async fn reject_unproven(pool: &PgPool, job: &Job) -> Result<()> {
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(());
    }
    let songs: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM entity_metadata m USING entities t
         WHERE t.id=m.entity_id AND t.parent_id=$1 AND t.kind='track'
           AND m.lookup_request_key IS NULL AND m.provider_entity_key IS NOT NULL
         RETURNING m.entity_id",
    )
    .bind(job.id)
    .fetch_all(&mut *tx)
    .await?;
    for id in songs.into_iter().chain([job.id]) {
        snapshots::clear_projection(&mut tx, id).await?;
    }
    sqlx::query(
        // A bound album is ready, and a ready row must name its record.
        "UPDATE entity_metadata SET match_state='needs_review',next_retry_at=NULL,
            provider_entity_key=NULL,document_key=NULL WHERE entity_id=$1",
    )
    .bind(job.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut job = Job::find(pool, job.id).await?;
    job.provider = None;
    terminal(pool, &job, "needs_review", Some("album_tracks_differ")).await
}

async fn terminal(pool: &PgPool, job: &Job, state: &str, error: Option<&str>) -> Result<()> {
    let mut tx = pool.begin().await?;
    // A song or album that closes without a match reads its parent again. The
    // parent is locked first, as its publication does: that locks the parent
    // and then its children, and the other order deadlocks with it. A parent
    // that is being published right now is waited for, or it would count as
    // not published and not be read again.
    if state == "no_match" && job.provider.is_none() {
        sqlx::query(
            "SELECT FROM entity_metadata WHERE entity_id=(SELECT parent_id FROM entities WHERE id=$1)
             FOR NO KEY UPDATE",
        )
        .bind(job.id)
        .execute(&mut *tx)
        .await?;
    }
    if job.lock(&mut tx).await? {
        sqlx::query(
            "UPDATE entity_metadata SET match_state=$2,next_retry_at=NULL,last_error=$3,
            review_choice_key=NULL,refresh_request_key=NULL WHERE entity_id=$1",
        )
        .bind(job.id)
        .bind(state)
        .bind(error)
        .execute(&mut *tx)
        .await?;
        if matches!(state, "no_match" | "needs_review") && job.provider.is_none() {
            // Songs normally match through their album. Without one, each song
            // gets its own lookup by title, artist and length.
            sqlx::query(
                "INSERT INTO entity_metadata(entity_id,language,next_retry_at)
                 SELECT track.id,m.language,now() FROM entities album
                 JOIN entity_metadata m ON m.entity_id=album.id
                 JOIN entities track ON track.parent_id=album.id AND track.kind='track'
                 WHERE album.id=$1 AND album.kind='album' AND track.available
                 ON CONFLICT(entity_id) DO NOTHING",
            )
            .bind(job.id)
            .execute(&mut *tx)
            .await?;
        }
        if state == "no_match" && job.provider.is_none() {
            let parent: Option<Uuid> =
                sqlx::query_scalar("SELECT parent_id FROM entities WHERE id=$1")
                    .bind(job.id)
                    .fetch_one(&mut *tx)
                    .await?;
            if let Some(parent) = parent {
                hierarchy::queue(&mut tx, vec![parent]).await?;
                // A new library leaves thousands of items due for a refresh.
                // This song waits for its album, so the album goes first.
                sqlx::query(
                    "UPDATE entity_metadata SET next_retry_at=now()-interval '1 day'
                     WHERE entity_id=$1 AND match_state='ready' AND next_retry_at IS NOT NULL",
                )
                .bind(parent)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
    }
    Ok(())
}
