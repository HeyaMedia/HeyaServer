use super::*;
use crate::library;
use std::path::PathBuf;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/maintenance",
            get_with(maintenance, |op| {
                admin(op,"adminLibraryMaintenance")
                    .summary("Read the library's optional metadata tasks")
                    .response::<200, Json<Option<MaintenanceSettings>>>()
            }).put_with(set_maintenance, |op| {
                admin(op,"adminSetLibraryMaintenance")
                    .summary("Choose work for the existing metadata refresh schedule")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/markers",
            post_with(markers, |op| {
                admin(op, "adminDetectMarkers")
                    .summary("Compare episode audio to find repeated openings and closing credits")
                    .response::<202, Json<Queued>>()
            }),
        )
        .api_route(
            "/v1/admin/roots",
            get_with(roots, |op| {
                admin(op, "adminRoots")
                    .summary("List directories approved for remote library registration")
                    .response::<200, Json<Vec<PathBuf>>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries",
            get_with(libraries, |op| {
                admin(op, "adminLibraries")
                    .summary("List configured libraries and indexed storage")
                    .response::<200, Json<Vec<Library>>>()
            })
            .post_with(create, |op| {
                admin(op, "adminAddLibrary")
                    .summary("Register an approved directory")
                    .response::<201, Json<Registered>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}",
            patch_with(configure, |op| {
                admin(op, "adminConfigureLibrary")
                    .summary("Edit a library or move its root and queue a rescan")
                    .response::<204, ()>()
            })
            .delete_with(remove, |op| {
                admin(op, "adminDeleteLibrary")
                    .summary("Remove the local index and grants while keeping media files on disk")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/scans",
            post_with(start, |op| {
                admin(op, "adminStartScan")
                    .summary("Queue a library scan and return its River job ID")
                    .response::<202, Json<Queued>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/probes",
            post_with(start_probes, |op| {
                let op = admin(op, "adminStartProbes")
                    .summary("Queue a bounded batch of pending media probes")
                    .response::<202, Json<Queued>>();
                errors::<404>(op, &["not_found"])
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/issues",
            get_with(issues, |op| {
                admin(op, "adminLibraryIssues")
                    .summary("Find missing files, unrecognized names and probe failures")
                    .response_with::<200, Json<Vec<Issue>>, _>(total_header)
            }),
        )
        .api_route(
            "/v1/admin/scans",
            get_with(scans, |op| {
                admin(op, "adminScans")
                    .summary("Follow active scans and review earlier attempts")
                    .response_with::<200, Json<Vec<Attempt>>, _>(total_header)
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "AdminLibrary")]
struct Library {
    id: Uuid,
    name: String,
    #[schemars(with = "library::Kind")]
    kind: String,
    root_path: String,
    smb_url: Option<String>,
    watch: bool,
    scheduled: bool,
    enrich: bool,
    refresh_metadata: bool,
    upstream: bool,
    indexed: bool,
    scanned_at: Option<crate::Timestamp>,
    #[schemars(with = "Option<library::Report>")]
    last_report: Option<Value>,
    last_attempt_id: Option<i64>,
    scan_processed: Option<i64>,
    scan_total: Option<i64>,
    publication_pending: bool,
    processing_retrying: i64,
    #[schemars(extend("enum" = ["walking","inspecting","publishing","completed","failed","cancelled","interrupted",null]))]
    last_stage: Option<String>,
    #[schemars(extend("enum" = ["root_offline","empty_library","changed_during_scan","inspection_failed","database_error","io_error","scan_failed",null]))]
    last_error_code: Option<String>,
    items: i64,
    missing: i64,
    /// Files with scheduled or retrying processing after inventory completion.
    processing_pending: i64,
    /// Files that exhausted processing retries or require a new observation.
    processing_failed: i64,
    /// Sum over indexed paths. Linked files can reference the same physical bytes.
    indexed_bytes: i64,
}
async fn libraries(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<Library>>> {
    Ok(Json(sqlx::query_as("SELECT l.id,l.name,l.kind,l.root_path,l.smb_url,l.watch,l.scheduled,l.enrich,l.refresh_metadata,l.upstream,l.indexed,
        l.scanned_at,l.last_report,latest.processed scan_processed,latest.total scan_total,
        l.scan_catalog_dirty publication_pending,
        (SELECT count(*) FROM library_file_work w WHERE w.library_id=l.id AND w.due IS NOT NULL AND w.attempts>0) processing_retrying,
        latest.id last_attempt_id,latest.stage last_stage,latest.error_code last_error_code,(SELECT count(*) FROM media_item WHERE library_id=l.id AND available) items,
        count(f.id) FILTER(WHERE f.missing_since IS NOT NULL) missing,
        (SELECT count(*) FROM library_file_work w WHERE w.library_id=l.id AND w.due IS NOT NULL) processing_pending,
        (SELECT count(*) FROM library_file_work w WHERE w.library_id=l.id AND w.due IS NULL AND w.error_code IS NOT NULL) processing_failed,
        coalesce(sum(f.size_bytes) FILTER(WHERE f.missing_since IS NULL),0)::bigint indexed_bytes
        FROM library l LEFT JOIN library_file f ON f.library_id=l.id AND NOT f.retired
        LEFT JOIN LATERAL (SELECT r.id,r.processed,r.total,CASE WHEN r.finished_at IS NULL AND p.pid IS NULL THEN 'interrupted' ELSE r.stage END stage,r.error_code
        FROM scan_run r LEFT JOIN pg_stat_activity p ON p.pid=r.backend_pid AND p.backend_start<=r.started_at
        WHERE r.library_id=l.id ORDER BY r.id DESC LIMIT 1) latest ON true
        GROUP BY l.id,latest.id,latest.processed,latest.total,latest.stage,latest.error_code ORDER BY l.name").fetch_all(&pool).await?))
}

#[derive(Deserialize, Serialize, JsonSchema, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
struct MaintenanceSettings {
    version: Option<Uuid>,
    artwork: bool,
    cast_members: bool,
    ratings: bool,
    missing_episodes: bool,
}

async fn maintenance(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Option<MaintenanceSettings>>> {
    if !sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_maintenance') IS NOT NULL")
        .fetch_one(&pool).await? {
        return Ok(Json(None));
    }
    let settings = sqlx::query_as(
        "SELECT m.version,coalesce(m.artwork,false) artwork,coalesce(m.cast_members,false) cast_members,
         coalesce(m.ratings,false) ratings,coalesce(m.missing_episodes,false) missing_episodes
         FROM library l LEFT JOIN library_maintenance m ON m.library_id=l.id WHERE l.id=$1",
    ).bind(id).fetch_one(&pool).await?;
    Ok(Json(Some(settings)))
}

async fn set_maintenance(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(data): Json<MaintenanceSettings>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    if !sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_maintenance') IS NOT NULL")
        .fetch_one(&mut *tx).await? {
        return Err(conflict("maintenance_unavailable"));
    }
    let kind: String = sqlx::query_scalar("SELECT kind FROM library WHERE id=$1 FOR UPDATE")
        .bind(id).fetch_one(&mut *tx).await?;
    if data.missing_episodes && !matches!(kind.as_str(), "tv" | "anime") {
        return Err(invalid());
    }
    let current: Option<Uuid> = sqlx::query_scalar("SELECT version FROM library_maintenance WHERE library_id=$1 FOR UPDATE")
        .bind(id).fetch_optional(&mut *tx).await?;
    if current != data.version {
        return Err(conflict("maintenance_changed"));
    }
    let changed = sqlx::query(
        "INSERT INTO library_maintenance AS m(library_id,artwork,cast_members,ratings,missing_episodes)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT(library_id) DO UPDATE SET
            artwork=$2,cast_members=$3,ratings=$4,missing_episodes=$5,
            version=excluded.version,after_id=NULL,next_batch=now()
         WHERE (m.artwork,m.cast_members,m.ratings,m.missing_episodes) IS DISTINCT FROM ($2,$3,$4,$5)",
    ).bind(id).bind(data.artwork).bind(data.cast_members).bind(data.ratings)
        .bind(data.missing_episodes).execute(&mut *tx).await?;
    if changed.rows_affected()!=0 {
        audit(&mut tx,&actor,"library.maintenance",id).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn allowed() -> Vec<PathBuf> {
    std::env::var_os("HEYA_LIBRARY_ROOTS")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|p| p.is_absolute())
                .collect()
        })
        .unwrap_or_default()
}
async fn roots(_: Admin) -> Json<Vec<PathBuf>> {
    Json(allowed())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NewLibrary {
    name: String,
    kind: library::Kind,
    root_path: PathBuf,
}
#[derive(Serialize, JsonSchema)]
struct Registered {
    id: Uuid,
}
fn valid_name(name: &str) -> bool {
    name.trim() == name
        && (1..=160).contains(&name.chars().count())
        && !name.chars().any(char::is_control)
}
async fn create(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<NewLibrary>,
) -> Result<(StatusCode, Json<Registered>)> {
    if !valid_name(&input.name) {
        return Err(invalid());
    }
    let (path, smb_url) = approved(input.root_path).await?;
    let mut tx = pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO library(name,kind,root_path,smb_url) VALUES($1,$2,$3,$4) RETURNING id",
    )
    .bind(input.name)
    .bind(input.kind)
    .bind(path)
    .bind(smb_url)
    .fetch_one(&mut *tx)
    .await?;
    audit(&mut tx, &actor, "library.created", id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Registered { id })))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "LibrarySettings")]
struct Settings {
    name: Option<String>,
    /// Choose a directory under an approved root. Existing grants transfer to the new directory.
    root_path: Option<PathBuf>,
    watch: Option<bool>,
    scheduled: Option<bool>,
    enrich: Option<bool>,
    refresh_metadata: Option<bool>,
    upstream: Option<bool>,
}
async fn configure(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(data): Json<Settings>,
) -> Result<StatusCode> {
    if data.name.as_deref().is_some_and(|s| !valid_name(s)) {
        return Err(invalid());
    }
    let root = match data.root_path {
        Some(root) => Some(approved(root).await?),
        None => None,
    };
    let mut tx = pool.begin().await?;
    if let Some((path, smb_url)) = root {
        lock_inventory(&mut tx, id).await?;
        let old: String =
            sqlx::query_scalar("SELECT root_path FROM library WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if path != old {
            // Keep stable item IDs and progress. Publish sources only after inspecting the new tree.
            sqlx::query("DELETE FROM library_bootstrap WHERE library_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE library SET root_path=$2,link_root=NULL,smb_url=$3,
                watch=watch AND $3 IS NULL,indexed=false,scanned_at=NULL,last_report=NULL,
                scan_catalog_dirty=false,scan_catalog_changes=0,scan_catalog_window=4096 WHERE id=$1")
                .bind(id).bind(path).bind(&smb_url).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM library_file_work WHERE library_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM file_ticket t USING library_file f WHERE f.id=t.file_id AND f.library_id=$1")
                .bind(id).execute(&mut *tx).await?;
            sqlx::query("UPDATE library_file SET missing_since=now() WHERE library_id=$1 AND missing_since IS NULL")
                .bind(id).execute(&mut *tx).await?;
            sqlx::query("UPDATE media_item SET available=false WHERE library_id=$1 AND available")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            let job = library::request(&pool, &mut tx, id, smb_url.is_none(), false)
                .await
                .map_err(ApiError::unavailable)?;
            audit(&mut tx, &actor, "library.relocated", id).await?;
            audit(&mut tx, &actor, "scan.requested", job).await?;
        }
    }
    if data.watch == Some(true)
        && sqlx::query_scalar::<_, bool>(
            "SELECT smb_url IS NOT NULL FROM library WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(conflict("network_watch_unsupported"));
    }
    sqlx::query("UPDATE library SET name=coalesce($2,name),watch=coalesce($3,watch),scheduled=coalesce($4,scheduled),
        enrich=coalesce($5,enrich),upstream=coalesce($6,upstream),refresh_metadata=coalesce($7,refresh_metadata),
        indexed=indexed AND enrich=coalesce($5,enrich) AND upstream=coalesce($6,upstream)
        WHERE id=$1 RETURNING id").bind(id).bind(data.name).bind(data.watch).bind(data.scheduled)
        .bind(data.enrich).bind(data.upstream).bind(data.refresh_metadata).fetch_one(&mut *tx).await?;
    audit(&mut tx, &actor, "library.configured", id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "ScanOptions")]
struct Options {
    reprobe: bool,
    verify: bool,
}
#[derive(Serialize, JsonSchema)]
struct Queued {
    job_id: i64,
}
async fn start(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Options>,
) -> Result<(StatusCode, Json<Queued>)> {
    let mut tx = riverqueue::database::begin_postgres(&pool).await?;
    sqlx::query("SELECT id FROM library WHERE id=$1 FOR SHARE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let job_id = library::request(&pool, &mut tx, id, input.reprobe, input.verify)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "scan.requested", job_id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct DeferredProbeOptions {
    /// Maximum pending files to process. The default is 250.
    #[schemars(range(min = 1, max = 1000))]
    limit: Option<u32>,
}

async fn start_probes(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<DeferredProbeOptions>,
) -> Result<(StatusCode, Json<Queued>)> {
    let limit = input.limit.unwrap_or(library::deferred::DEFAULT_LIMIT);
    if !(1..=library::deferred::MAX_LIMIT).contains(&limit) {
        return Err(invalid());
    }
    let mut tx = riverqueue::database::begin_postgres(&pool).await?;
    let media: bool =
        sqlx::query_scalar("SELECT kind <> 'books' FROM library WHERE id=$1 FOR SHARE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if !media {
        return Err(invalid());
    }
    let job_id = library::deferred::enqueue(&pool, &mut tx, id, limit)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "probe.requested", job_id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}

#[derive(Deserialize, JsonSchema)]
struct IssueFilter {
    scope: Option<String>,
    q: Option<String>,
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
    limit: Option<i64>,
}
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Issue {
    id: Uuid,
    path: String,
    #[schemars(extend("enum" = ["primary","extra","nfo","plexmatch","artwork","subtitle","lyrics","index"]))]
    class: String,
    #[schemars(extend("enum" = ["unrecognized_name","invalid_sidecar","sidecar_conflict","sidecar_unverified","source_changed","inspection_failed",null]))]
    issue: Option<String>,
    #[schemars(extend("enum" = ["invalid_document","invalid_comic","invalid_media","sample_decode_failed","no_media_stream",null]))]
    probe_error: Option<String>,
    missing: bool,
}
async fn issues(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(q): Query<IssueFilter>,
) -> Result<List<Issue>> {
    sqlx::query("SELECT id FROM library WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    let scope = match q.scope.as_deref().unwrap_or("all") {
        "all" => "issue IS NOT NULL OR probe ? 'error' OR missing_since IS NOT NULL",
        "missing" => "missing_since IS NOT NULL",
        "inspection" => "missing_since IS NULL AND (probe ? 'error' OR issue IN ('inspection_failed','source_changed'))",
        "unresolved" => "missing_since IS NULL AND NOT coalesce(probe ? 'error',false) AND issue IS NOT NULL AND issue NOT IN ('inspection_failed','source_changed')",
        "sidecars" => "missing_since IS NULL AND issue IN ('invalid_sidecar','sidecar_conflict','sidecar_unverified')",
        _ => return Err(invalid()),
    };
    let term = q.q.as_deref().unwrap_or_default().trim();
    if term.len()>512 || term.chars().any(char::is_control) {
        return Err(invalid());
    }
    let source = |builder: &mut sqlx::QueryBuilder<sqlx::Postgres>| {
        builder.push(" FROM library_file WHERE library_id=").push_bind(id)
            .push(" AND NOT retired AND (").push(scope).push(")");
        if !term.is_empty() {
            builder.push(" AND strpos(lower(path),lower(").push_bind(term.to_owned()).push("))>0");
        }
    };
    let total = if q.include_total == Some(true) {
        let mut builder = sqlx::QueryBuilder::new("SELECT count(*)");
        source(&mut builder);
        Some(builder.build_query_scalar().fetch_one(&pool).await?)
    } else {
        None
    };
    let mut builder = sqlx::QueryBuilder::new("SELECT id,path,class,issue,probe->>'error' probe_error,
        missing_since IS NOT NULL missing");
    source(&mut builder);
    builder.push(" ORDER BY path,id LIMIT ").push_bind(limit(q.limit))
        .push(" OFFSET ").push_bind(offset(q.offset,None)?);
    Ok(page(builder.build_query_as().fetch_all(&pool).await?,total))
}

#[derive(Deserialize, JsonSchema)]
struct ScanFilter {
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
    library_id: Option<Uuid>,
    job_id: Option<i64>,
    active: Option<bool>,
    before: Option<i64>,
    limit: Option<i64>,
}
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Attempt {
    id: i64,
    library_id: Uuid,
    library: String,
    job_id: Option<i64>,
    #[schemars(extend("enum" = ["walking","inspecting","publishing","completed","failed","cancelled","interrupted"]))]
    stage: String,
    started_at: crate::Timestamp,
    finished_at: Option<crate::Timestamp>,
    total: Option<i64>,
    processed: i64,
    /// During an SMB bootstrap the scanner checkpoints top-level entries.
    #[schemars(extend("enum" = ["entries","files"]))]
    progress_unit: String,
    #[schemars(extend("enum" = ["root_offline","empty_library","changed_during_scan","inspection_failed","database_error","io_error","scan_failed",null]))]
    error_code: Option<String>,
    #[schemars(with = "Option<library::Report>")]
    report: Option<Value>,
}
async fn scans(
    _: Admin,
    State(pool): State<PgPool>,
    Query(q): Query<ScanFilter>,
) -> Result<List<Attempt>> {
    let total = if q.include_total == Some(true) {
        Some(
            sqlx::query_scalar(
                "SELECT count(*) FROM scan_run r
        LEFT JOIN pg_stat_activity p ON p.pid=r.backend_pid AND p.backend_start<=r.started_at
        WHERE ($1::uuid IS NULL OR r.library_id=$1) AND ($2::bigint IS NULL OR r.job_id=$2)
        AND (NOT $3 OR (r.finished_at IS NULL AND p.pid IS NOT NULL))",
            )
            .bind(q.library_id)
            .bind(q.job_id)
            .bind(q.active.unwrap_or(false))
            .fetch_one(&pool)
            .await?,
        )
    } else {
        None
    };
    Ok(page(sqlx::query_as("SELECT r.id,r.library_id,l.name library,r.job_id,
        CASE WHEN r.finished_at IS NULL AND p.pid IS NULL THEN 'interrupted' ELSE r.stage END stage,
        r.started_at,r.finished_at,r.total,r.processed,r.error_code,r.report,
        CASE WHEN r.stage='walking' THEN 'entries' ELSE 'files' END progress_unit
        FROM scan_run r JOIN library l ON l.id=r.library_id
        LEFT JOIN pg_stat_activity p ON p.pid=r.backend_pid AND p.backend_start<=r.started_at
        WHERE ($1::uuid IS NULL OR r.library_id=$1) AND ($2::bigint IS NULL OR r.job_id=$2)
        AND (NOT $3 OR (r.finished_at IS NULL AND p.pid IS NOT NULL)) AND ($4::bigint IS NULL OR r.id<$4)
        ORDER BY r.id DESC LIMIT $5 OFFSET $6")
        .bind(q.library_id).bind(q.job_id).bind(q.active.unwrap_or(false)).bind(q.before).bind(limit(q.limit)).bind(offset(q.offset,q.before)?).fetch_all(&pool).await?,total))
}

async fn approved(root: PathBuf) -> Result<(String, Option<String>)> {
    let forbidden = || ApiError::new(StatusCode::FORBIDDEN, "root_not_allowed");
    let roots = allowed();
    if let Some(input) = root.to_str().filter(|s| library::smb::is_url(s)) {
        let (url, path) = library::smb::registration(input.to_owned())
            .await
            .map_err(|_| forbidden())?;
        if !roots.iter().any(|r| PathBuf::from(&path).starts_with(r)) {
            return Err(forbidden());
        }
        return Ok((path, Some(url)));
    }
    if !root.is_absolute() {
        return Err(invalid());
    }
    if !roots.iter().any(|r| root.starts_with(r)) {
        return Err(forbidden());
    }
    let path = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| forbidden())?;
    if !roots.iter().any(|r| path.starts_with(r))
        || !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_dir())
    {
        return Err(forbidden());
    }
    let smb_url = library::smb::mounted_url(&path)
        .await
        .map_err(|_| forbidden())?;
    Ok((path.to_str().ok_or_else(invalid)?.to_owned(), smb_url))
}

async fn lock_inventory(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    let lock = library::scan_lock(id);
    let sqlx::postgres::PgAdvisoryLockKey::BigInt(key) = lock.key() else {
        unreachable!()
    };
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(*key)
        .fetch_one(conn)
        .await?;
    if !acquired {
        return Err(conflict("scan_active"));
    }
    Ok(())
}

async fn remove(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    lock_inventory(&mut tx, id).await?;
    sqlx::query("SELECT id FROM library WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "library.deleted", id).await?;
    // Restrict cleanup to bindings of this library. A snapshot can still
    // serve another library or an independent CLI binding.
    sqlx::query("DELETE FROM metadata_snapshot s WHERE EXISTS(
          SELECT FROM metadata_item m JOIN media_item i ON i.id::text=m.local_id
          WHERE i.library_id=$1 AND m.entity_id=s.entity_id AND m.language=s.language)
        AND NOT EXISTS(SELECT FROM metadata_item m LEFT JOIN media_item i ON i.id::text=m.local_id
          WHERE i.library_id IS DISTINCT FROM $1 AND m.entity_id=s.entity_id AND m.language=s.language)")
        .bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM metadata_item m USING media_item i WHERE m.local_id=i.id::text AND i.library_id=$1")
        .bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM library WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn markers(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Queued>)> {
    let mut tx = pool.begin().await?;
    let eligible: bool =
        sqlx::query_scalar("SELECT kind IN ('tv','anime') FROM library WHERE id=$1 FOR SHARE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if !eligible {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "episode_library_required",
        ));
    }
    let job_id = library::markers::queue(&pool, &mut tx, id)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "library.markers", id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}
