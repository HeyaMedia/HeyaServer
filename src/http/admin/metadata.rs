use super::*;
use crate::metadata::{Recheck, recheck};
use heya_metadata_client::api::Hit;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/review",
            get_with(review_page, |op| {
                admin(op, "adminLibraryReview")
                    .summary("Review local evidence and match decisions in one library")
                    .response::<200, Json<ReviewPage>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/review",
            post_with(decide, |op| {
                admin(op, "adminReviewDecision")
                    .summary("Apply one versioned local decision or queue a replacement match")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}",
            get_with(lookup, |op| {
                admin(op, "adminLookup")
                    .summary("Read the current match and candidate list for one available item")
                    .response::<200, Json<Lookup>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/refresh",
            post_with(refresh_item, |op| {
                admin(op, "adminRefreshItem")
                    .summary("Revalidate the current matched record without changing its identity")
                    .response::<202, Json<Revalidation>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/metadata/refresh",
            post_with(refresh_library, |op| {
                admin(op, "adminRefreshLibrary")
                    .summary("Queue conditional reads of matched records in an enabled library")
                    .response::<202, Json<Revalidation>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata",
            get_with(lookups, |op| {
                admin(op, "adminLookups")
                    .summary("View item lookups, pending choices and snapshot errors")
                    .response_with::<200, Json<Vec<Lookup>>, _>(total_header)
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/retry",
            post_with(retry, |op| {
                admin(op, "adminRetryLookup")
                    .summary("Retry the current lookup or reopen one eligible parent scope")
                    .response::<202, ()>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/select",
            post_with(select, |op| {
                admin(op, "adminSelectLookup")
                    .summary("Choose a candidate from this item's current result")
                    .response::<202, ()>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewFilter {
    scope: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ReviewCounts {
    pending: i64,
    matched: i64,
    rejected: i64,
    retryable: i64,
    blocked: i64,
    total: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ReviewRow {
    id: Uuid,
    kind: String,
    title: String,
    year: Option<i32>,
    status: String,
    reason: String,
    state: Option<String>,
    enabled: bool,
    has_lookup: bool,
    version: String,
    entity_id: Option<Uuid>,
    proposed: Option<String>,
    local_title: Option<String>,
    evidence: String,
    sidecars: Vec<String>,
    duplicates: Vec<String>,
    absolute_order: bool,
    number: Option<i32>,
    latest: Option<String>,
    occurred_at: Option<crate::Timestamp>,
}

#[derive(Serialize, JsonSchema)]
struct ReviewPage {
    counts: Option<ReviewCounts>,
    rows: Vec<ReviewRow>,
}

async fn review_ready(conn: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('library_review_queue') IS NOT NULL")
        .fetch_one(conn).await
}

async fn review_page(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<ReviewFilter>,
) -> Result<Json<ReviewPage>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY").execute(&mut *tx).await?;
    sqlx::query("SELECT id FROM library WHERE id=$1").bind(id).fetch_one(&mut *tx).await?;
    if !review_ready(&mut tx).await? {
        return Ok(Json(ReviewPage { counts: None, rows: vec![] }));
    }
    let scope = match filter.scope.as_deref().unwrap_or("attention") {
        "attention" => "q.status IN ('pending','retryable','blocked')",
        "all" => "true",
        "pending" => "q.status='pending'",
        "matched" => "q.status='matched'",
        "rejected" => "q.status='rejected'",
        "retryable" => "q.status='retryable'",
        "blocked" => "q.status='blocked'",
        "ambiguous" => "q.state='needs_selection'",
        "missing" => "q.state IS NULL OR q.state IN ('no_match','deleted')",
        "expired" => "q.error_code LIKE '%expired%' OR q.error_code='candidate_not_found' OR q.refresh_error LIKE '%expired%'",
        "conflicts" => "q.issue IS NOT NULL OR q.error_code LIKE '%conflict%' OR q.refresh_error LIKE '%conflict%'",
        "duplicates" => "EXISTS(SELECT FROM library_review_duplicates d WHERE d.id=q.id)",
        "seasons" => "q.kind='season'",
        _ => return Err(invalid()),
    };
    let mut summary = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "SELECT count(*) FILTER(WHERE status='pending') pending,
            count(*) FILTER(WHERE status='matched') matched,
            count(*) FILTER(WHERE status='rejected') rejected,
            count(*) FILTER(WHERE status='retryable') retryable,
            count(*) FILTER(WHERE status='blocked') blocked,
            count(*) FILTER(WHERE ",
    );
    summary.push(scope).push(") total FROM library_review_queue q WHERE q.library_id=").push_bind(id);
    let counts = summary.build_query_as::<ReviewCounts>().fetch_one(&mut *tx).await?;
    // Expand evidence only for this page. Never return paths, probe JSON,
    // service payloads, private receipts, or arbitrary XML fields.
    let mut page = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "WITH page AS MATERIALIZED (SELECT * FROM library_review_queue q WHERE q.library_id=",
    );
    page.push_bind(id).push(" AND (").push(scope).push(") ORDER BY q.id LIMIT ")
        .push_bind(limit(filter.limit).min(50)).push(" OFFSET ").push_bind(offset(filter.offset,None)?);
    page.push(r#")
        SELECT q.id,q.title,q.kind,q.year,q.status,q.state,q.enabled,q.has_lookup,q.version,
               q.entity_id,q.absolute_order,q.number,m.local_edits->>'title' local_title,
               coalesce(q.issue,CASE WHEN q.replacing THEN 'replacement_pending'
                   WHEN NOT q.enabled AND q.state IS DISTINCT FROM 'ready' THEN 'enrichment_disabled'
                   WHEN NOT q.has_lookup AND p.id IS NOT NULL AND pm.state IS DISTINCT FROM 'ready' THEN 'parent_unmatched'
                   WHEN NOT q.has_lookup THEN 'missing_lookup_evidence' END,
                   q.error_code,q.refresh_error,q.state,'missing_lookup_evidence') reason,
               coalesce(m.outcome#>>'{candidates,0,title}',
                   CASE WHEN m.state IN ('queued','pending','failed') THEN m.payload->>'entity_id' END,
                   s.edition#>>'{record,title}',t.entity_id::text) proposed,
               concat_ws(' · ',p.title,i.creator,i.year::text,
                   CASE WHEN i.number IS NOT NULL THEN '#'||i.number END,
                   nullif(i.ids,'{}'::jsonb)::text,m.original#>>'{evidence,title}') evidence,
               ARRAY(SELECT DISTINCT left(concat_ws(' · ',n.sidecar->>'kind',n.sidecar->>'title',
                       n.sidecar->>'year',n.sidecar->>'season',nullif(n.sidecar->'ids','{}'::jsonb)::text),320)
                   FROM media_source ms JOIN library_file f ON f.id=ms.file_id
                   CROSS JOIN LATERAL jsonb_array_elements(f.companions) c
                   JOIN library_file n ON n.library_id=q.library_id AND n.path=c->>'path'
                   WHERE ms.item_id=q.id AND f.issue IS NOT NULL AND n.sidecar IS NOT NULL
                     AND NOT n.retired AND n.missing_since IS NULL LIMIT 4) sidecars,
               ARRAY(SELECT concat_ws(' · ',d.title,d.year::text,d.other_id::text)
                   FROM library_review_duplicates d WHERE d.id=q.id ORDER BY d.other_id LIMIT 5) duplicates,
               last.action latest,last.occurred_at
        FROM page q JOIN media_item i ON i.id=q.id
        LEFT JOIN media_item p ON p.id=i.parent_id
        LEFT JOIN metadata_item pm ON pm.local_id=p.id::text
        LEFT JOIN metadata_item m ON m.local_id=q.id::text
        LEFT JOIN metadata_target t ON t.local_id=m.local_id
        LEFT JOIN metadata_snapshot s ON s.entity_id=t.entity_id AND s.language=t.language
        LEFT JOIN LATERAL (
            SELECT action,occurred_at FROM admin_event WHERE subject=q.id::text
            UNION ALL SELECT operation,occurred_at FROM library_review_event WHERE item_id=q.id
            ORDER BY occurred_at DESC LIMIT 1
        ) last ON true ORDER BY q.id"#);
    let rows = page.build_query_as::<ReviewRow>().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(ReviewPage { counts: Some(counts), rows }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReviewAction {
    Reject,
    Reopen,
    EditTitle,
    ResetTitle,
    Match,
    Original,
    Season,
    Absolute,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewDecision {
    library_id: Uuid,
    version: String,
    action: ReviewAction,
    title: Option<String>,
    entity_id: Option<Uuid>,
}

async fn decide(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<ReviewDecision>,
) -> Result<StatusCode> {
    use ReviewAction::*;
    let mut tx = pool.begin().await?;
    if !review_ready(&mut tx).await? {
        return Err(conflict("review_unavailable"));
    }
    let enabled: bool = sqlx::query_scalar("SELECT enrich FROM library WHERE id=$1 FOR UPDATE")
        .bind(input.library_id).fetch_one(&mut *tx).await?;
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM media_item WHERE id=$1 AND library_id=$2 AND available FOR UPDATE",
    ).bind(id).bind(input.library_id).fetch_one(&mut *tx).await?;
    let local = id.to_string();
    sqlx::query("SELECT local_id FROM metadata_item WHERE local_id=$1 FOR UPDATE")
        .bind(&local).fetch_optional(&mut *tx).await?;
    let Some((fingerprint, state, replacing, number)) = sqlx::query_as::<_, (String,Option<String>,bool,Option<i32>)>(
        "SELECT fingerprint,state,replacing,number FROM library_review_queue WHERE id=$1 AND version=$2",
    ).bind(id).bind(&input.version).fetch_optional(&mut *tx).await? else {
        return Err(conflict("review_changed"));
    };
    let operation = match &input.action {
        Reject => "metadata.rejected",
        Reopen => "metadata.reopened",
        EditTitle => "metadata.title_edited",
        ResetTitle => "metadata.title_reset",
        Match => "metadata.rematched",
        Original => "metadata.original_requested",
        Season => "metadata.season_order",
        Absolute => "metadata.absolute_order",
    };
    sqlx::query(
        "INSERT INTO library_review_event(item_id,operation,evidence,original,choices,previous_edits,previous_entity)
         SELECT i.id,$2,jsonb_build_object('title',i.title,'year',i.year,'ids',i.ids,'number',i.number,
                    'state',q.state,'issue',q.issue,'error',q.error_code,'absolute_order',q.absolute_order),
                m.original,library_review_proposals(m.outcome),m.local_edits,m.entity_id
         FROM media_item i JOIN library_review_queue q ON q.id=i.id
         LEFT JOIN metadata_item m ON m.local_id=i.id::text WHERE i.id=$1",
    ).bind(id).bind(operation).execute(&mut *tx).await?;
    match input.action {
        Reject | Reopen => {
            let dismissed = matches!(input.action, Reject).then_some(fingerprint);
            sqlx::query("INSERT INTO library_review_decision(item_id,dismissed) VALUES ($1,$2)
                ON CONFLICT(item_id) DO UPDATE SET dismissed=excluded.dismissed")
                .bind(id).bind(dismissed).execute(&mut *tx).await?;
        }
        EditTitle | ResetTitle => {
            let title = if matches!(input.action, EditTitle) {
                Some(input.title.as_deref().map(str::trim).filter(|title| {
                    !title.is_empty() && title.chars().count()<=256 && !title.chars().any(char::is_control)
                }).ok_or_else(invalid)?)
            } else {
                None
            };
            let saved = sqlx::query("UPDATE metadata_item SET local_edits=CASE WHEN $2::text IS NULL
                    THEN local_edits-'title' ELSE jsonb_set(local_edits,'{title}',to_jsonb($2::text)) END
                WHERE local_id=$1 AND local_edits->>'title' IS DISTINCT FROM $2")
                .bind(&local).bind(title).execute(&mut *tx).await?;
            if saved.rows_affected()!=1 {
                return Err(conflict("title_unchanged"));
            }
        }
        Match | Original => {
            if !enabled || state.is_none() || matches!(state.as_deref(),Some("queued" | "pending")) || replacing {
                return Err(conflict("match_busy_or_disabled"));
            }
            let entity = if matches!(input.action, Match) {
                Some(input.entity_id.filter(|v| !v.is_nil()).ok_or_else(invalid)?)
            } else {
                None
            };
            // Mirror select_in. Keep original, local edits, the existing entity
            // and its language until the recovery worker validates a new edition.
            let changed = sqlx::query(
                "UPDATE metadata_item SET intent=$2,payload=jsonb_build_object('key',$2::uuid) ||
                    CASE WHEN $3::uuid IS NULL THEN original ELSE jsonb_build_object('entity_id',$3,
                         'evidence',jsonb_build_object('kind',original#>>'{evidence,kind}',
                         'language',original#>>'{evidence,language}')) END,
                    state='queued',request_id=NULL,outcome=NULL,error_code=NULL,attempts=0,identity_rechecks=0,due=now()
                 WHERE local_id=$1 AND original#>>'{evidence,kind}'=ANY($4)
                   AND original#>>'{evidence,language}' IS NOT NULL",
            ).bind(&local).bind(Uuid::new_v4()).bind(entity).bind(&heya_metadata_client::api::KINDS[..])
                .execute(&mut *tx).await?;
            if changed.rows_affected()!=1 {
                return Err(conflict("missing_lookup_evidence"));
            }
        }
        Season | Absolute => {
            let absolute = matches!(input.action, Absolute);
            if kind!="season" || number.is_none() {
                return Err(conflict("numbered_season_required"));
            }
            if absolute && !sqlx::query_scalar::<_, bool>(
                "SELECT count(*)>0 AND count(*)=count(DISTINCT absolute) AND min(absolute)>0
                 FROM media_item WHERE parent_id=$1 AND kind='episode' AND available",
            ).bind(id).fetch_one(&mut *tx).await? {
                return Err(conflict("absolute_positions_required"));
            }
            sqlx::query("INSERT INTO library_review_decision(item_id,absolute_order) VALUES ($1,$2)
                ON CONFLICT(item_id) DO UPDATE SET absolute_order=excluded.absolute_order")
                .bind(id).bind(absolute).execute(&mut *tx).await?;
            // Invalidate any in-flight reconciliation, even when the new
            // parent record is still pending. Leave bound children alone.
            sqlx::query("UPDATE metadata_hierarchy_job SET generation=gen_random_uuid(),after_id=NULL,
                links=NULL,due=NULL WHERE scope_id=$1").bind(id).execute(&mut *tx).await?;
            if enabled {
                crate::metadata::queue_hierarchy(&mut tx, vec![id]).await?;
            }
        }
    }
    audit(&mut tx,&actor,operation,id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize, JsonSchema)]
#[schemars(rename = "LookupFilter")]
struct Filter {
    library_id: Option<Uuid>,
    /// Use blocked for available items without a lookup row. no_match also includes these items.
    state: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Lookup {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    title: String,
    enabled: bool,
    #[schemars(extend("enum" = ["queued","pending","ready","no_match","needs_selection","failed","deleted"]))]
    state: String,
    attempts: i32,
    request_id: Option<Uuid>,
    entity_id: Option<Uuid>,
    /// An upstream error code or a local transport error. Providers can introduce new codes.
    error_code: Option<String>,
    due: Option<crate::Timestamp>,
    refresh_pending: bool,
    checked_at: Option<crate::Timestamp>,
    refresh_error: Option<String>,
    #[schemars(with = "Vec<Hit>")]
    candidates: sqlx::types::Json<Vec<Hit>>,
}

async fn lookups(
    _: Admin,
    State(pool): State<PgPool>,
    Query(f): Query<Filter>,
) -> Result<List<Lookup>> {
    let total = if f.include_total == Some(true) {
        Some(
            sqlx::QueryBuilder::new("SELECT count(*) FROM (")
                .push(ITEMS)
                .push(") AS filtered")
                .build_query_scalar()
                .bind(f.library_id)
                .bind(&f.state)
                .bind(None::<Uuid>)
                .fetch_one(&pool)
                .await?,
        )
    } else {
        None
    };
    Ok(page(read(pool, f, None).await?, total))
}

async fn lookup(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Lookup>> {
    read(pool, Filter::default(), Some(id))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(hidden)
}
// Include missing bindings without writing synthetic intents. Page the local
// IDs first so diagnosing ancestors never expands the full library.
const ITEMS: &str = "
    SELECT i.id,i.library_id,i.kind,i.title,i.disc,i.number,i.creator,i.parent_id,i.ids,
           m.local_id,m.entity_id,m.language,m.state,m.error_code,m.request_id,m.attempts,m.due,m.outcome
    FROM media_item i LEFT JOIN metadata_item m ON m.local_id=i.id::text
    WHERE i.available AND ($1::uuid IS NULL OR i.library_id=$1)
      AND ($2::text IS NULL OR coalesce(m.state,'no_match')=$2 OR ($2='blocked' AND m.local_id IS NULL))
      AND ($3::uuid IS NULL OR i.id=$3)
      AND (m.local_id IS NOT NULL OR (i.kind IN
        ('artist','album','track','movie','tv','anime','episode','book','audiobook')
        OR (i.kind='season' AND i.number IS NOT NULL)))";

async fn read(pool: PgPool, f: Filter, id: Option<Uuid>) -> Result<Vec<Lookup>> {
    let bindings = if crate::metadata::integrated(&pool).await? {
        "metadata_target"
    } else {
        "metadata_item"
    };
    let rows = sqlx::QueryBuilder::new("WITH page AS MATERIALIZED (")
        .push(ITEMS)
        .push(
            " ORDER BY m.due DESC NULLS LAST,i.id LIMIT $4 OFFSET $5)
         SELECT i.id,i.library_id,i.kind,i.title,l.enrich enabled,
           coalesce(i.state,'no_match') AS state,coalesce(i.attempts,j.attempts,0) attempts,
           i.request_id,i.entity_id,
           CASE
             WHEN i.error_code IS NOT NULL AND i.error_code<>'parent_required' THEN i.error_code
             WHEN i.state IN ('queued','pending') AND sync.last_error_at>coalesce(sync.last_sync_at,'-infinity')
                THEN 'sync_deferred'
             WHEN i.state='ready' AND b.entity_id IS DISTINCT FROM i.entity_id THEN 'replacement_pending'
             WHEN i.local_id IS NOT NULL AND i.error_code IS DISTINCT FROM 'parent_required'
                THEN CASE WHEN i.state='no_match' THEN 'no_match' END
             WHEN NOT l.enrich THEN 'enrichment_disabled'
             WHEN NOT (i.kind=ANY($6)) AND i.kind IN ('book','audiobook') THEN 'unsupported_kind'
             WHEN i.local_id IS NULL AND i.kind IN ('album','track') AND i.ids<>'{}'
                THEN 'lookup_not_queued'
             WHEN i.kind='track' AND (coalesce(i.disc,0)<1 OR coalesce(i.number,0)<1)
                THEN 'missing_track_position'
             WHEN i.kind IN ('track','album') AND nullif(trim(i.creator),'') IS NULL
                THEN 'missing_artist_credit'
             WHEN i.kind NOT IN ('track','album','episode','season') THEN 'missing_lookup_evidence'
             WHEN p.id IS NULL OR NOT p.available THEN 'parent_missing'
             WHEN parent.state IS NULL OR parent.state='no_match' THEN 'parent_unmatched'
             WHEN parent.state IN ('queued','pending') THEN 'parent_pending'
             WHEN parent.state='needs_selection' THEN 'parent_selection_required'
             WHEN parent.state<>'ready' THEN 'parent_failed'
             WHEN ps.edition IS NULL AND ps.error_code IS NOT NULL THEN 'parent_refresh_failed'
             WHEN ps.edition IS NULL THEN 'parent_refresh_pending'
             WHEN j.due IS NOT NULL THEN coalesce(j.error_code,'parent_reconciliation_pending')
             WHEN j.scope_id IS NULL THEN 'parent_reconciliation_required'
             ELSE coalesce(j.error_code,'no_consistent_match')
           END error_code,
           CASE WHEN i.state IN ('queued','pending') THEN i.due
                WHEN i.local_id IS NULL OR i.error_code='parent_required' THEN j.due
                WHEN s.wanted THEN s.due END due,
           coalesce(s.wanted,false) refresh_pending,s.checked_at,s.error_code refresh_error,
           CASE WHEN i.state='needs_selection' THEN coalesce(i.outcome->'candidates','[]') ELSE '[]' END candidates
         FROM page i JOIN library l ON l.id=i.library_id CROSS JOIN metadata_sync sync
         LEFT JOIN ",
        )
        .push(bindings)
        .push(
            " b ON b.local_id=i.local_id
         LEFT JOIN metadata_snapshot s ON s.entity_id=b.entity_id AND s.language=b.language
         LEFT JOIN media_item p ON p.id=i.parent_id
         LEFT JOIN metadata_item parent ON parent.local_id=
            (CASE WHEN p.kind='season' AND p.number IS NULL THEN p.parent_id ELSE p.id END)::text
         LEFT JOIN metadata_snapshot ps ON ps.entity_id=parent.entity_id AND ps.language=parent.language
         LEFT JOIN metadata_hierarchy_job j ON j.scope_id=p.id
         ORDER BY i.due DESC NULLS LAST,i.id",
        )
        .build_query_as()
        .bind(f.library_id)
        .bind(f.state)
        .bind(id)
        .bind(limit(f.limit))
        .bind(offset(f.offset, None)?)
        .bind(&heya_metadata_client::api::KINDS[..])
        .fetch_all(&pool)
        .await?;
    Ok(rows)
}

async fn active(tx: &mut PgConnection, id: Uuid) -> Result<()> {
    let enabled: bool = sqlx::query_scalar(
        "SELECT l.enrich FROM media_item i JOIN library l ON l.id=i.library_id
        WHERE i.id=$1 AND i.available FOR SHARE",
    )
    .bind(id)
    .fetch_one(tx)
    .await?;
    if !enabled {
        return Err(conflict("enrichment_disabled"));
    }
    Ok(())
}

async fn retry(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    let changed = sqlx::query(
        "UPDATE metadata_item SET intent=$2,
            payload=(CASE WHEN error_code='candidate_not_found'
                          THEN original ELSE payload END)||jsonb_build_object('key',$2::uuid),
            state='queued',request_id=NULL,outcome=NULL,error_code=NULL,attempts=0,identity_rechecks=0,due=now()
         WHERE local_id=$1 AND state IN ('failed','no_match','needs_selection','deleted')
           AND error_code IS DISTINCT FROM 'parent_required'
           AND payload#>>'{evidence,kind}'=ANY($3)",
    )
    .bind(id.to_string())
    .bind(Uuid::new_v4())
    .bind(&heya_metadata_client::api::KINDS[..])
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        let queued = sqlx::query(
            "INSERT INTO metadata_hierarchy_job AS j(scope_id)
             SELECT p.scope_id FROM metadata_hierarchy_child c
             JOIN metadata_hierarchy_parent p ON p.scope_id=c.parent_id
             WHERE c.id=$1 AND (c.kind<>'track' OR (c.number>0 AND c.disc>0))
               AND (c.kind NOT IN ('track','album') OR nullif(trim(c.creator),'') IS NOT NULL)
             ON CONFLICT(scope_id) DO UPDATE SET generation=excluded.generation,after_id=NULL,
                links=NULL,due=now(),attempts=0,error_code=NULL WHERE j.due IS NULL",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if queued.rows_affected() != 1 {
            return Err(conflict("not_retryable"));
        }
    }
    audit(&mut tx, &actor, "metadata.retried", id).await?;
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, JsonSchema)]
struct Choice {
    /// Use the provider candidate token when present, otherwise the catalog ID.
    choice: Uuid,
}

async fn select(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(data): Json<Choice>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    if !crate::metadata::select_in(&mut tx, &id.to_string(), data.choice).await? {
        return Err(conflict("invalid_candidate"));
    }
    audit(&mut tx, &actor, "metadata.selected", id).await?;
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Serialize, JsonSchema)]
struct Revalidation {
    /// Distinct records newly marked for refresh. Pending work is not counted twice.
    queued: i64,
}

async fn refresh_item(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Revalidation>)> {
    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    let matched:bool=sqlx::query_scalar("SELECT state='ready' AND entity_id IS NOT NULL FROM metadata_item WHERE local_id=$1 FOR SHARE")
        .bind(id.to_string()).fetch_one(&mut *tx).await?;
    if !matched {
        return Err(conflict("match_required"));
    }
    let queued = recheck(&mut tx, Recheck::Item(id)).await?;
    if queued > 0 {
        audit(&mut tx, &actor, "metadata.refreshed", id).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Revalidation { queued })))
}

async fn refresh_library(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Revalidation>)> {
    let mut tx = pool.begin().await?;
    let enabled: bool = sqlx::query_scalar("SELECT enrich FROM library WHERE id=$1 FOR SHARE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !enabled {
        return Err(conflict("enrichment_disabled"));
    }
    let queued = recheck(&mut tx, Recheck::Library(id)).await?;
    if queued > 0 {
        audit(&mut tx, &actor, "library.refreshed", id).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Revalidation { queued })))
}
