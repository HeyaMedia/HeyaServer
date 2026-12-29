//! Durable matching intents reconstructed from local catalog evidence.
use super::{Tx, documents, evidence, snapshots};
use anyhow::{Context, Result, ensure};
use heya_metadata_client::{
    Client, Error,
    api::{Discovery, Hit, LookupState},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

pub fn fingerprint(input: &Discovery) -> Result<String> {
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
                         SELECT FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key='year')",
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
pub async fn start_root(conn: &mut PgConnection, id: Uuid) -> Result<bool> {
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
pub async fn retry_in(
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
pub async fn select_in(tx: &mut Tx<'_>, item: &str, selected: Uuid) -> sqlx::Result<bool> {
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
pub async fn pin(conn: &mut PgConnection, id: Uuid, provider: Uuid) -> sqlx::Result<bool> {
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

// Two minutes. Credits and release cuts differ by less.
const RUNTIME_TOLERANCE_MS: i64 = 120_000;

/// Whether a local length agrees with the runtime of a film.
pub fn same_runtime(duration_ms: i64, minutes: i32) -> bool {
    minutes > 0 && (i64::from(minutes) * 60_000 - duration_ms).abs() <= RUNTIME_TOLERANCE_MS
}

pub fn review_client() -> Result<Client> {
    super::service::required()
}

/// Search saved records only. Browsing options never starts a replacement or provider job.
pub async fn review_search(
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

pub async fn review_candidates(pool: &PgPool, id: Uuid) -> Result<Vec<Hit>> {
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
    let overrides: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value FROM entity_fields WHERE field_type='edit' AND entity_id=$1 ORDER BY key",
    )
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

/// The fingerprint of one version of a file, as AcoustID takes it.
pub struct Sound {
    pub stamp: String,
    pub seconds: i64,
    pub fingerprint: String,
}
