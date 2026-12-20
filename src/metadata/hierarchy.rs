//! Resolve a bounded page of local siblings against one matched parent.
//! Keep the list while processing further pages of the same scope.
mod read;
mod resolve;

use super::{Tx, items};
use anyhow::{Context, Result};
use heya_metadata_client::{
    Client, Uuid,
    api::{Discovery, Link, Lookup, Record},
};
pub(crate) use read::EditionCache;
use serde::Serialize;
use sqlx::{PgConnection, PgPool, types::Json};

const CHILD_LIMIT: i64 = 32;

#[derive(sqlx::FromRow)]
struct Parent {
    scope_id: Uuid,
    library_id: Uuid,
    kind: String,
    number: Option<i32>,
    ids: Json<std::collections::BTreeMap<String, String>>,
    binding_id: String,
    entity_id: Uuid,
    language: String,
    record: Json<Record>,
    revision: i64,
    title: String,
    year: Option<i32>,
    artist_id: Option<Uuid>,
    artist_record: Option<Json<Record>>,
    generation: Uuid,
    after_id: Option<Uuid>,
    links: Option<Json<Vec<Link>>>,
}

#[derive(sqlx::FromRow)]
struct Child {
    id: Uuid,
    kind: String,
    title: String,
    creator: Option<String>,
    year: Option<i32>,
    disc: Option<i32>,
    number: Option<i32>,
    absolute: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct Evidence {
    #[sqlx(flatten)]
    child: Child,
    ids: Json<heya_metadata_client::api::Claims>,
}

/// Select new work with no metadata HTTP calls or changes to local bindings.
pub async fn backfill(
    pool: &PgPool,
    library: Option<&str>,
    limit: i64,
    retry_errors: bool,
) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let library_id: Option<Uuid> = if let Some(name) = library {
        Some(
            sqlx::query_scalar("SELECT id FROM library WHERE name=$1 AND enrich FOR SHARE")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?
                .context("expected a library with metadata lookups enabled")?,
        )
    } else {
        None
    };
    let queued = sqlx::query(
        "INSERT INTO metadata_hierarchy_job AS j(scope_id)
         SELECT p.scope_id FROM metadata_hierarchy_parent p
         LEFT JOIN metadata_hierarchy_job previous USING(scope_id)
         WHERE ($1::uuid IS NULL OR p.library_id=$1)
           AND (previous.scope_id IS NULL OR ($3 AND previous.due IS NULL AND previous.error_code IS NOT NULL))
           AND EXISTS(SELECT FROM metadata_hierarchy_child c WHERE c.parent_id=p.scope_id)
         ORDER BY p.scope_id LIMIT $2
         ON CONFLICT(scope_id) DO UPDATE SET generation=excluded.generation,after_id=NULL,
            links=NULL,due=now(),attempts=0,error_code=NULL
         WHERE $3 AND j.due IS NULL AND j.error_code IS NOT NULL",
    )
    .bind(library_id)
    .bind(limit)
    .bind(retry_errors)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(queued.rows_affected())
}

/// Reopen a scope when its local children or its matched record change.
pub async fn queue(conn: &mut PgConnection, scopes: Vec<Uuid>) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO metadata_hierarchy_job(scope_id)
         SELECT p.scope_id FROM unnest($1::uuid[]) AS v(id)
         JOIN metadata_hierarchy_parent p ON p.scope_id=v.id
         WHERE EXISTS(SELECT FROM metadata_hierarchy_child c WHERE c.parent_id=p.scope_id)
         ORDER BY p.scope_id
         ON CONFLICT(scope_id) DO UPDATE SET generation=excluded.generation,after_id=NULL,
            links=NULL,due=now(),attempts=0,error_code=NULL",
    )
    .bind(scopes)
    .execute(conn)
    .await?;
    Ok(())
}

// A direct lookup can finish after the parent has already been processed.
pub(super) async fn dependency(tx: &mut Tx<'_>, local: &str) -> sqlx::Result<()> {
    let parents = sqlx::query_scalar(
        "SELECT parent_id FROM metadata_hierarchy_child WHERE id::text=$1",
    )
    .bind(local)
    .fetch_all(&mut **tx)
    .await?;
    queue(tx, parents).await
}

pub(super) async fn changed_sources(tx: &mut Tx<'_>, ids: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO metadata_changed_scope(scope_id)
         SELECT DISTINCT scope_id FROM metadata_hierarchy_source WHERE entity_id=ANY($1)
         ON CONFLICT DO NOTHING",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn reconcile_scopes(pool: &PgPool) -> Result<()> {
    let mut tx = pool.begin().await?;
    let mut scopes: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM metadata_changed_scope WHERE scope_id IN
            (SELECT scope_id FROM metadata_changed_scope ORDER BY scope_id LIMIT 16)
         RETURNING scope_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    // Older, completed jobs have no edition dependencies. Visit their keys
    // once after integration, excluding parked failures and active backoff.
    let initialized: bool = sqlx::query_scalar("SELECT scopes_initialized FROM metadata_recovery")
        .fetch_one(&mut *tx).await?;
    if !initialized {
        let page: Vec<(Uuid, bool)> = sqlx::query_as(
            "SELECT i.id, j.scope_id IS NULL OR (j.due IS NULL AND j.error_code IS NULL)
             FROM media_item i
             LEFT JOIN metadata_hierarchy_job j ON j.scope_id=i.id
             CROSS JOIN metadata_recovery r
             WHERE i.kind IN ('artist','album','tv','anime','season') AND i.available
               AND (r.scope_after IS NULL OR i.id>r.scope_after)
             ORDER BY i.id LIMIT 16",
        )
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("UPDATE metadata_recovery SET scope_after=$1,scopes_initialized=$2")
            .bind(page.last().map(|(id, _)| *id))
            .bind(page.len() < 16)
            .execute(&mut *tx).await?;
        scopes.extend(page.into_iter().filter_map(|(id, idle)| idle.then_some(id)));
    }
    if !scopes.is_empty() {
        scopes.sort_unstable();
        scopes.dedup();
        queue(&mut tx, scopes).await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn matched(tx: &mut Tx<'_>, local_id: &str) -> sqlx::Result<()> {
    let scopes = sqlx::query_scalar(
        "WITH owner AS MATERIALIZED (
            SELECT id FROM media_item WHERE id::text=$1 AND available
              AND kind IN ('tv','anime','artist','album','season')
         )
         SELECT id FROM owner
         UNION ALL
         SELECT s.id FROM owner p JOIN media_item s ON s.parent_id=p.id
         WHERE s.available AND s.kind='season' AND s.number IS NULL",
    )
    .bind(local_id)
    .fetch_all(&mut **tx)
    .await?;
    if !scopes.is_empty() {
        queue(tx, scopes).await?;
    }
    Ok(())
}

pub async fn published(tx: &mut Tx<'_>, id: Uuid, language: &str) -> sqlx::Result<()> {
    let scopes = sqlx::query_scalar(
        "WITH owners AS MATERIALIZED (
            SELECT i.id FROM metadata_item b JOIN media_item i ON i.id::text=b.local_id
            WHERE b.entity_id=$1 AND b.language=$2 AND b.state='ready' AND i.available
              AND i.kind IN ('tv','anime','artist','album','season')
         )
         SELECT id FROM owners
         UNION
         SELECT s.id FROM owners p JOIN media_item s ON s.parent_id=p.id
         WHERE s.available AND ((s.kind='season' AND s.number IS NULL) OR s.kind='album')",
    )
    .bind(id)
    .bind(language)
    .fetch_all(&mut **tx)
    .await?;
    if !scopes.is_empty() {
        queue(tx, scopes).await?;
    }
    Ok(())
}

#[derive(Default, Serialize, schemars::JsonSchema)]
pub struct Report {
    pub(crate) scopes: u64,
    pub(crate) bound: u64,
}

pub async fn tick(
    pool: &PgPool, client: &Client, cache: &mut EditionCache, integrated: bool,
) -> Result<Report> {
    // Waiting provider receipts still consume capacity during backoff.
    // Reaching two pages pauses new scopes, never the status consumer.
    let bindings = if integrated { "metadata_target" } else { "metadata_item" };
    let waiting: bool = sqlx::QueryBuilder::new(
        "SELECT EXISTS (
        SELECT FROM metadata_snapshot s WHERE s.wanted
        AND (s.due<=now() OR s.pending_request IS NOT NULL) AND EXISTS(
            SELECT FROM ",
    )
    .push(bindings)
    .push(
        " m JOIN media_item i ON i.id::text=m.local_id
            JOIN library l ON l.id=i.library_id
            WHERE m.entity_id=s.entity_id AND m.language=s.language AND i.available AND l.enrich
        ) LIMIT 1 OFFSET 99
    ) OR EXISTS (SELECT FROM metadata_snapshot WHERE wanted AND error_code IN ('queue_full','rate_limited') AND due>now())
      OR EXISTS (SELECT FROM metadata_item WHERE state='queued' AND error_code IN ('queue_full','rate_limited') AND due>now())",
    )
    .build_query_scalar()
    .fetch_one(pool)
    .await?;
    if waiting {
        return Ok(Report::default());
    }
    if integrated {
        reconcile_scopes(pool).await?;
    }
    let Some(mut parent) = sqlx::query_as::<_, Parent>(
        "SELECT p.*,j.generation,j.after_id,j.links,s.title,s.year,snap.revision,a.entity_id AS artist_id,
                artist.edition->'record' AS artist_record
         FROM metadata_hierarchy_job j JOIN metadata_hierarchy_parent p USING(scope_id)
         JOIN metadata_snapshot snap ON snap.entity_id=p.entity_id AND snap.language=p.language
         JOIN media_item s ON s.id=p.scope_id
         LEFT JOIN metadata_item a ON p.kind='album' AND a.local_id=s.parent_id::text AND a.state='ready'
         LEFT JOIN metadata_snapshot artist ON artist.entity_id=a.entity_id AND artist.language=a.language
         WHERE j.due<=now() AND NOT snap.reset_revision AND snap.revision IS NOT NULL
         ORDER BY j.due,j.scope_id LIMIT 1",
    )
    .fetch_optional(pool)
    .await?
    else {
        return Ok(Report::default());
    };
    let mut children = sqlx::query_as::<_, Evidence>(
        "SELECT c.*,i.ids FROM metadata_hierarchy_child c JOIN media_item i ON i.id=c.id
         WHERE c.parent_id=$1 AND c.id>coalesce($2,'00000000-0000-0000-0000-000000000000'::uuid)
         ORDER BY c.id LIMIT $3",
    )
    .bind(parent.scope_id)
    .bind(parent.after_id)
    .bind(CHILD_LIMIT + 1)
    .fetch_all(pool)
    .await?;
    let more = children.len() > CHILD_LIMIT as usize;
    children.truncate(CHILD_LIMIT as usize);
    let mut sources = std::collections::BTreeSet::new();
    let new_list = parent.links.is_none();
    let links = match parent.links.take() {
        Some(Json(links)) => Ok(links),
        None if children.is_empty() => Ok(vec![]),
        None => read::scope(client, &parent, cache, &mut sources).await,
    };
    let mut tx = pool.begin().await?;
    if !current(&mut tx, &parent).await? {
        return Ok(Report::default());
    }
    if integrated && new_list && parent.kind == "album" && (links.is_ok() || !sources.is_empty()) {
        sqlx::query("DELETE FROM metadata_hierarchy_source WHERE scope_id=$1")
            .bind(parent.scope_id).execute(&mut *tx).await?;
        if !sources.is_empty() {
            sqlx::query(
                "INSERT INTO metadata_hierarchy_source(scope_id,entity_id) SELECT $1,unnest($2::uuid[])",
            )
            .bind(parent.scope_id)
            .bind(sources.into_iter().collect::<Vec<_>>())
            .execute(&mut *tx)
            .await?;
        }
    }
    let links = match links {
        Ok(links) => links,
        Err(e) => {
            let (code, retry) = match &e {
                read::Error::Changed => ("list_changed", true),
                read::Error::Pending(_) => ("edition_pending", true),
                read::Error::Limit => ("list_limit", false),
                read::Error::Invalid => ("invalid_list", false),
                read::Error::Remote(err) => (items::code(err), items::transient(err)),
            };
            let delay = match &e {
                read::Error::Pending(delay) => delay.as_secs_f64(),
                _ => 0.0,
            };
            if matches!(e, read::Error::Changed) {
                sqlx::query(
                    "UPDATE metadata_snapshot SET wanted=true,due=now() WHERE entity_id=$1
                     AND language=$2 AND revision=$3 AND NOT wanted AND error_code IS NULL",
                )
                .bind(parent.entity_id).bind(&parent.language).bind(parent.revision)
                .execute(&mut *tx).await?;
            }
            sqlx::query(
                "UPDATE metadata_hierarchy_job SET attempts=attempts+1,error_code=$2,
                   due=CASE WHEN $3 AND attempts<5 THEN now()+make_interval(
                      secs=>greatest($4::double precision,30*(1<<attempts))) END
                 WHERE scope_id=$1",
            )
            .bind(parent.scope_id)
            .bind(code)
            .bind(retry)
            .bind(delay)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(Report {
                scopes: 1,
                bound: 0,
            });
        }
    };
    let bindings: Vec<_> = children
        .iter()
        .filter_map(|e| resolve::binding(&parent, &e.child, &e.ids, &links))
        .collect();
    let bound = save(&mut tx, &parent, &bindings).await?;
    let after_id = children.last().map(|e| e.child.id);
    let more = more && !links.is_empty();
    sqlx::query(
        "UPDATE metadata_hierarchy_job SET after_id=$2, links=$3,
            error_code=CASE WHEN NOT $4 AND EXISTS(
               SELECT FROM metadata_hierarchy_child WHERE parent_id=$1)
               THEN 'no_consistent_match' END,attempts=0,
            due=CASE WHEN $4 THEN now() END WHERE scope_id=$1",
    )
    .bind(parent.scope_id)
    .bind(after_id)
    .bind(more.then_some(Json(links)))
    .bind(more)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Report { scopes: 1, bound })
}

// Scanner transactions take the same library lock before writing local items.
// The generation prevents an older list from committing after a requeue.
async fn current(tx: &mut Tx<'_>, job: &Parent) -> sqlx::Result<bool> {
    let enabled: Option<bool> =
        sqlx::query_scalar("SELECT enrich FROM library WHERE id=$1 FOR SHARE")
            .bind(job.library_id)
            .fetch_optional(&mut **tx)
            .await?;
    if enabled != Some(true) {
        return Ok(false);
    }
    let binding: Option<bool> = sqlx::query_scalar(
        "SELECT state='ready' AND entity_id=$2 AND language=$3
         FROM metadata_item WHERE local_id=$1 FOR SHARE",
    )
    .bind(&job.binding_id)
    .bind(job.entity_id)
    .bind(&job.language)
    .fetch_optional(&mut **tx)
    .await?;
    if binding != Some(true) {
        return Ok(false);
    }
    if let Some(artist) = job.artist_id {
        let still_matched: Option<bool> = sqlx::query_scalar(
            "SELECT a.state='ready' AND a.entity_id=$2
             FROM media_item s JOIN metadata_item a ON a.local_id=s.parent_id::text
             WHERE s.id=$1 FOR SHARE OF a",
        )
        .bind(job.scope_id)
        .bind(artist)
        .fetch_optional(&mut **tx)
        .await?;
        if still_matched != Some(true) {
            return Ok(false);
        }
    }
    let generation: Option<Uuid> = sqlx::query_scalar(
        "SELECT generation FROM metadata_hierarchy_job j JOIN metadata_hierarchy_parent p USING(scope_id)
         WHERE scope_id=$1 AND p.binding_id=$2 FOR UPDATE OF j",
    )
    .bind(job.scope_id)
    .bind(&job.binding_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(generation == Some(job.generation))
}

#[derive(Serialize)]
struct Binding {
    local_id: Uuid,
    entity_id: Uuid,
    payload: Lookup,
}

impl Binding {
    fn new(parent: &Parent, child: &Child, id: Uuid, kind: &str) -> Self {
        Self {
            local_id: child.id,
            entity_id: id,
            payload: Lookup {
                key: Uuid::new_v4(),
                entity_id: Some(id),
                candidate: None,
                evidence: Discovery {
                    kind: kind.into(),
                    language: Some(parent.language.clone()),
                    ..Default::default()
                },
                sections: vec![],
            },
        }
    }
}

async fn save(tx: &mut Tx<'_>, parent: &Parent, bindings: &[Binding]) -> Result<u64> {
    if bindings.is_empty() {
        return Ok(0);
    }
    let count: i64 = sqlx::query_scalar(
        "WITH saved AS (
            INSERT INTO metadata_item AS b(local_id,intent,original,payload,state,entity_id,language)
            SELECT x.local_id::text,(x.payload->>'key')::uuid,x.payload-'key',x.payload,
                   'ready',x.entity_id,$2
            FROM jsonb_to_recordset($1) AS x(local_id uuid,entity_id uuid,payload jsonb)
            ON CONFLICT(local_id) DO UPDATE SET intent=excluded.intent,
               payload=excluded.payload,state='ready',entity_id=excluded.entity_id,
               language=excluded.language,request_id=NULL,outcome=NULL,error_code=NULL,attempts=0
            WHERE b.state='no_match' AND b.error_code='parent_required' AND b.entity_id IS NULL
               AND b.local_edits='{}' AND b.payload-'key'=b.original
            RETURNING local_id,entity_id,language
         ), snapshots AS (
            INSERT INTO metadata_snapshot(entity_id,language)
            SELECT DISTINCT entity_id,language FROM saved ORDER BY entity_id,language
            ON CONFLICT DO NOTHING
         )
         SELECT count(*) FROM saved",
    )
    .bind(Json::<&[Binding]>(bindings))
    .bind(&parent.language)
    .fetch_one(&mut **tx)
    .await?;
    // A snapshot can already exist when another library matched the same item.
    // Start the next layer without scheduling a duplicate snapshot refresh.
    let ids = bindings.iter().map(|binding| binding.local_id).collect();
    queue(tx, ids).await?;
    Ok(count as u64)
}
