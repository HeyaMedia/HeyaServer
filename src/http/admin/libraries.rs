use std::{path::PathBuf, time::Duration};

use super::*;
use crate::library::{
    self,
    volume::{self, paths},
};

const SMB_FAILURES: &[&str] = &[
    "smb_unreachable",
    "smb_denied",
    "smb_not_found",
    "smb_failed",
];
const PATH_CONFLICTS: &[&str] = &[
    "scan_active",
    "library_path_exists",
    "library_path_in_use",
    "library_last_path",
    "folder_in_use",
];

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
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
                    .summary("List libraries, storage paths and their latest scans")
                    .response::<200, Json<Vec<Library>>>()
            })
            .post_with(create, |op| {
                let op = errors::<409>(
                    admin(op, "adminAddLibrary"),
                    &["already_exists", "library_path_exists", "folder_in_use"],
                );
                errors::<502>(op, SMB_FAILURES)
                    .summary("Register a library with its initial paths")
                    .response::<201, Json<Registered>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}",
            patch_with(configure, |op| {
                admin(op, "adminConfigureLibrary")
                    .summary("Edit a library name and settings")
                    .response::<204, ()>()
            })
            .delete_with(remove, |op| {
                admin(op, "adminDeleteLibrary")
                    .summary("Hide the library, revoke access and queue removal of its index")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/paths",
            get_with(list_paths, |op| {
                errors::<404>(admin(op, "adminLibraryPaths"), &["not_found"])
                    .summary("List the local and SMB paths in a library")
                    .response::<200, Json<Vec<paths::Registered>>>()
            })
            .post_with(add_path, |op| {
                errors::<502>(path_operation(op, "adminAddLibraryPath"), SMB_FAILURES)
                    .summary("Add a local or SMB directory to the library")
                    .response::<201, Json<Registered>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/paths/{path_id}",
            get_with(get_path, |op| {
                errors::<404>(admin(op, "adminLibraryPath"), &["not_found"])
                    .summary("Read the selected library path")
                    .response::<200, Json<paths::Registered>>()
            })
            .patch_with(replace_path, |op| {
                path_operation(op, "adminConfigureLibraryPath")
                    .summary("Edit an empty path or rotate a path's SMB credential")
                    .response::<204, ()>()
            })
            .delete_with(delete_path, |op| {
                path_operation(op, "adminDeleteLibraryPath")
                    .summary("Remove an empty path from a library with multiple paths")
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
                errors::<404>(admin(op, "adminStartProbes"), &["not_found"])
                    .summary("Queue a bounded batch of pending media probes")
                    .response::<202, Json<Queued>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/markers",
            post_with(markers, |op| {
                admin(op, "adminDetectMarkers")
                    .summary("Find openings and closing credits of a TV, anime or movie library")
                    .response::<202, Json<Queued>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/issues",
            get_with(issues, |op| {
                admin(op, "adminLibraryIssues")
                    .summary("Find missing files and inspection problems")
                    .response_with::<200, Json<Vec<Issue>>, _>(total_header)
            }),
        )
        .api_route(
            "/v1/admin/scans",
            get_with(scans, |op| {
                admin(op, "adminScans")
                    .summary("Follow active scans and review earlier attempts")
                    .response_with::<200, Json<Vec<Attempt>>, _>(total_header)
            })
            .post_with(scan_all, |op| {
                admin(op, "adminScanAllLibraries")
                    .summary("Queue a scan of every library")
                    .response::<202, Json<ScansQueued>>()
            })
            .delete_with(cancel_scans, |op| {
                admin(op, "adminCancelScans")
                    .summary("Cancel all running and waiting library scans")
                    .response::<200, Json<ScansCancelled>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/missing/held",
            get_with(held, |op| {
                errors::<404>(admin(op, "adminHeldFiles"), &["not_found"])
                    .summary("List the files that a scan did not find and did not mark")
                    .response::<200, Json<library::Held>>()
            })
            .post_with(confirm_held, |op| {
                let op = admin(op, "adminConfirmHeldFiles")
                    .summary("Mark the held files that are still not on disk as missing");
                let op = errors::<404>(op, &["not_found"]);
                errors::<409>(op, &["list_changed", "scan_active"])
                    .response::<200, Json<library::Confirmation>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/unread",
            get_with(unread, |op| {
                errors::<404>(admin(op, "adminUnreadPaths"), &["not_found"])
                    .summary("List the folders and files that the last scan could not read")
                    .response::<200, Json<library::Unread>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/missing",
            get_with(missing, |op| {
                admin(op, "adminMissingFiles")
                    .summary("Count the files and titles that are gone from disk")
                    .response::<200, Json<Missing>>()
            })
            .delete_with(remove_missing, |op| {
                admin(op, "adminRemoveMissingFiles")
                    .summary("Remove the records of missing files")
                    .description(
                        "Refuses when a library folder is offline, unreadable or empty. \
                         Titles with watch progress, list entries or local edits are kept and \
                         stay hidden. Files that hold a bookmark or queued chapter are kept.",
                    )
                    .response::<200, Json<MissingRemoved>>()
            }),
        )
}

fn path_operation<'a>(op: TransformOperation<'a>, name: &'static str) -> TransformOperation<'a> {
    let op = errors::<403>(admin(op, name), &["admin_required", "root_not_allowed"]);
    let op = errors::<404>(op, &["not_found"]);
    errors::<409>(op, PATH_CONFLICTS)
}

fn mutation_error(error: anyhow::Error) -> ApiError {
    let error = match error.downcast::<paths::FolderInUse>() {
        Ok(used) => return conflict("folder_in_use").naming(used.library),
        Err(error) => error,
    };
    match error.downcast::<paths::Conflict>() {
        Ok(error) => conflict(error.code()),
        Err(error) => match error.downcast::<sqlx::Error>() {
            Ok(error) => error.into(),
            Err(error) => ApiError::unavailable(error),
        },
    }
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AdminLibrary")]
struct Library {
    id: Uuid,
    name: String,
    kind: library::Kind,
    paths: Vec<paths::Registered>,
    scheduled: bool,
    enrich: bool,
    /// Zero disables periodic rechecks. New items and change events still sync.
    #[schemars(extend("enum" = [0, 30, 60, 90]))]
    metadata_refresh_days: i32,
    /// Language of titles, descriptions and artwork.
    metadata_language: String,
    /// Scan soon after files change in a local folder, or in the local folder
    /// of a share.
    watch: bool,
    /// New and changed episodes are queued for intro and credit detection.
    detect_markers: bool,
    /// Read NFO files and pictures beside the media. On unless turned off.
    use_local_data: bool,
    /// Build collections from provider data. On unless turned off.
    auto_collections: bool,
    /// Save pictures and seek-bar pictures beside the media. Off unless turned on.
    save_pictures: bool,
    /// Save details in NFO files beside the media. Off unless turned on.
    save_nfo: bool,
    watch_status: WatchStatus,
    scanned_at: Option<crate::Timestamp>,
    last_scan: Option<Attempt>,
    /// Other libraries that read a folder of this one too, from before a folder
    /// could be in one library only. Empty for most.
    shares_folders_with: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
struct WatchStatus {
    #[schemars(extend("enum" = ["watching", "off", "unsupported", "failed"]))]
    state: &'static str,
    /// Set when the state is failed.
    #[schemars(extend("enum" = ["folder_unavailable", "permission_denied", "watch_limit_reached", "watch_failed", "local_not_used", "not_running", null]))]
    reason: Option<&'static str>,
}

impl From<library::watch::Status> for WatchStatus {
    fn from(status: library::watch::Status) -> Self {
        use library::watch::Status;
        let (state, reason) = match status {
            Status::Off => ("off", None),
            Status::Watching => ("watching", None),
            Status::Unsupported => ("unsupported", None),
            Status::Failed(reason) => ("failed", Some(reason)),
        };
        Self { state, reason }
    }
}

#[derive(sqlx::FromRow)]
struct LibraryRow {
    id: Uuid,
    name: String,
    kind: library::Kind,
    scheduled: bool,
    enrich: bool,
    metadata_refresh_days: i32,
    metadata_language: Option<String>,
    watch: bool,
    detect_markers: bool,
    use_local_data: bool,
    auto_collections: bool,
    save_pictures: bool,
    save_nfo: bool,
    local: bool,
    scanned_at: Option<crate::Timestamp>,
}

async fn libraries(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<Library>>> {
    let rows: Vec<LibraryRow> = sqlx::query_as(
        "SELECT l.id,l.name,l.kind,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='scheduled_scans' AND c.value='true') scheduled,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='metadata_lookups' AND c.value='true') enrich,
            coalesce((SELECT c.value::integer FROM libraries_config c WHERE c.library_id=l.id
                AND c.library_path_id IS NULL AND c.key='metadata_refresh_days'
                AND c.value IN ('30','60','90')),0) AS metadata_refresh_days,
            (SELECT c.value FROM libraries_config c WHERE c.library_id=l.id
                AND c.library_path_id IS NULL AND c.key='metadata_language') AS metadata_language,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='watch' AND c.value='true') watch,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='marker_detection' AND c.value='true') detect_markers,
            NOT EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='use_local_data' AND c.value='false') use_local_data,
            NOT EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='auto_collections' AND c.value='false') auto_collections,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='save_pictures' AND c.value='true') save_pictures,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='save_nfo' AND c.value='true') save_nfo,
            EXISTS(SELECT FROM library_paths p LEFT JOIN libraries_config c
                  ON c.library_id=l.id AND c.library_path_id=p.id AND c.key='share_type'
                WHERE p.library_id=l.id AND (p.local_path IS NOT NULL OR c.value='file')) AS local,
            (SELECT r.finished_at FROM task_runs r WHERE r.library_id=l.id
               AND r.task='library_scan' AND r.outcome='completed' ORDER BY r.started_at DESC,r.id LIMIT 1) scanned_at
         FROM libraries l WHERE l.removed_at IS NULL ORDER BY l.name",
    ).fetch_all(&pool).await?;
    let mut shared = paths::shared(&mut *pool.acquire().await?)
        .await
        .map_err(mutation_error)?;
    let mut libraries = Vec::with_capacity(rows.len());
    for row in rows {
        let last_scan = last_scan(&pool, row.id).await?;
        let watch_status = library::watch::status(&pool, row.id, row.watch, row.local).await?;
        let mut paths = paths::list(&pool, row.id).await.map_err(mutation_error)?;
        futures_util::future::join_all(paths.iter_mut().map(|path| local_side(&pool, path))).await;
        libraries.push(Library {
            watch: row.watch,
            detect_markers: row.detect_markers,
            use_local_data: row.use_local_data,
            auto_collections: row.auto_collections,
            save_pictures: row.save_pictures,
            save_nfo: row.save_nfo,
            watch_status: watch_status.into(),
            id: row.id,
            name: row.name,
            kind: row.kind,
            scheduled: row.scheduled,
            enrich: row.enrich,
            metadata_refresh_days: row.metadata_refresh_days,
            metadata_language: row
                .metadata_language
                .unwrap_or_else(|| library::DEFAULT_LANGUAGE.into()),
            scanned_at: row.scanned_at,
            paths,
            last_scan,
            shares_folders_with: shared.remove(&row.id).unwrap_or_default(),
        });
    }
    Ok(Json(libraries))
}

pub(super) fn allowed() -> Vec<PathBuf> {
    std::env::var_os("HEYA_LIBRARY_ROOTS")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|path| path.is_absolute())
                .collect()
        })
        .unwrap_or_default()
}

async fn roots(_: Admin) -> Json<Vec<PathBuf>> {
    Json(allowed())
}

async fn prepare(input: paths::Input) -> Result<paths::Prepared> {
    // HEYA_LIBRARY_ROOTS optionally limits local folders. Unset, any folder is allowed.
    let roots = allowed();
    let inside = |path: &std::path::Path| {
        roots.is_empty() || roots.iter().any(|root| path.starts_with(root))
    };
    let forbidden = || ApiError::new(StatusCode::FORBIDDEN, "root_not_allowed");
    if let paths::Input::Local { path } = &input {
        if !path.is_absolute() {
            return Err(invalid());
        }
        if !inside(path) {
            return Err(forbidden());
        }
    }
    // The local path of a share is under the same limit. It need not be there
    // yet, so its name alone is checked.
    if let paths::Input::Smb {
        local_path: Some(local),
        ..
    } = &input
        && !local.is_empty()
    {
        let local = std::path::Path::new(local);
        let plain = local
            .components()
            .all(|part| !matches!(part, std::path::Component::ParentDir));
        if !plain || !inside(local) {
            return Err(forbidden());
        }
    }
    let path = input.prepare().await.map_err(|_| invalid())?;
    if let paths::Prepared::Local { path } = &path {
        if !inside(std::path::Path::new(path)) {
            return Err(forbidden());
        }
    }
    Ok(path)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NewLibrary {
    name: String,
    kind: library::Kind,
    /// A library can mix local and SMB directories.
    #[schemars(length(min = 1))]
    paths: Vec<paths::Input>,
}

#[derive(Serialize, JsonSchema)]
struct Registered {
    id: Uuid,
}

async fn prepare_new(input: paths::Input) -> Result<paths::Prepared> {
    let path = prepare(input).await?;
    path.check_new()
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, error.kind.code()))?;
    Ok(path)
}

async fn create(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<NewLibrary>,
) -> Result<(StatusCode, Json<Registered>)> {
    if !library::valid_name(&input.name) || input.paths.is_empty() {
        return Err(invalid());
    }
    let mut paths = Vec::with_capacity(input.paths.len());
    for path in input.paths {
        paths.push(prepare_new(path).await?);
    }
    let mut tx = pool.begin().await?;
    let id = library::create(&mut tx, &input.name, input.kind, paths)
        .await
        .map_err(mutation_error)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.created",
        "library",
        id,
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Registered { id })))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "LibrarySettings")]
struct Settings {
    name: Option<String>,
    scheduled: Option<bool>,
    enrich: Option<bool>,
    /// Set to 0 for no periodic refresh. Omit to keep the current interval.
    #[schemars(extend("enum" = [0, 30, 60, 90]))]
    metadata_refresh_days: Option<i32>,
    /// Watch local folders for changes. A library with only SMB paths refuses `true`.
    watch: Option<bool>,
    /// Queue new and changed episodes for intro and credit detection. TV and
    /// anime libraries only.
    detect_markers: Option<bool>,
    /// Read NFO files and pictures beside the media. Takes effect for NFO
    /// files at the next scan of a changed file.
    use_local_data: Option<bool>,
    /// Add newly matched titles to provider collections.
    auto_collections: Option<bool>,
    /// Save pictures and seek-bar pictures beside the media. Needs write
    /// access to the folder, and a local folder for an SMB path.
    save_pictures: Option<bool>,
    /// Save details in NFO files beside the media. Adds what is missing in the
    /// files of other programs.
    save_nfo: Option<bool>,
    /// A language such as `de-DE`. `default` returns to the server's language.
    /// Omit to keep the current one.
    metadata_language: Option<String>,
}

async fn configure(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(data): Json<Settings>,
) -> Result<StatusCode> {
    if data
        .name
        .as_deref()
        .is_some_and(|name| !library::valid_name(name))
    {
        return Err(invalid());
    }
    let mut tx = pool.begin().await?;
    library::lock_live(&mut tx, id).await?;
    if let Some(name) = data.name {
        sqlx::query("UPDATE libraries SET name=$2 WHERE id=$1")
            .bind(id)
            .bind(name)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(days) = data.metadata_refresh_days
        && !matches!(days, 0 | 30 | 60 | 90)
    {
        return Err(invalid());
    }
    if let Some(language) = data.metadata_language.as_deref()
        && !matches!(language, "" | "default")
        && heya_metadata_client::api::locale(Some(language)).is_none()
    {
        return Err(invalid());
    }
    library::configure(
        &mut tx,
        id,
        data.scheduled,
        data.enrich,
        data.metadata_refresh_days,
        data.metadata_language.as_deref(),
    )
    .await
    .map_err(mutation_error)?;
    if let Some(watch) = data.watch {
        let local: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM library_paths p LEFT JOIN libraries_config c
                  ON c.library_id=p.library_id AND c.library_path_id=p.id AND c.key='share_type'
                WHERE p.library_id=$1 AND (p.local_path IS NOT NULL OR c.value='file'))",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if watch && !local {
            return Err(conflict("network_watch_unsupported"));
        }
        let value = if watch { "true" } else { "false" };
        paths::set(&mut tx, id, None, "watch", value)
            .await
            .map_err(mutation_error)?;
    }
    if let Some(enabled) = data.detect_markers {
        let eligible: bool =
            sqlx::query_scalar("SELECT kind IN ('tv','anime') FROM libraries WHERE id=$1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if !eligible {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "episode_library_required",
            ));
        }
        library::markers::set_automatic(&mut tx, id, enabled)
            .await
            .map_err(mutation_error)?;
    }
    for (key, enabled) in [
        ("use_local_data", data.use_local_data),
        ("auto_collections", data.auto_collections),
        ("save_pictures", data.save_pictures),
        ("save_nfo", data.save_nfo),
    ] {
        if let Some(enabled) = enabled {
            paths::set(
                &mut tx,
                id,
                None,
                key,
                if enabled { "true" } else { "false" },
            )
            .await
            .map_err(mutation_error)?;
        }
    }
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.configured",
        "library",
        id,
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
struct PathIdentity {
    id: Uuid,
    path_id: Uuid,
}

async fn live(pool: &PgPool, id: Uuid) -> Result<()> {
    sqlx::query("SELECT id FROM libraries WHERE id=$1 AND removed_at IS NULL")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(())
}

async fn list_paths(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Vec<paths::Registered>>> {
    live(&pool, id).await?;
    let mut paths = paths::list(&pool, id).await.map_err(mutation_error)?;
    for path in &mut paths {
        local_side(&pool, path).await;
    }
    Ok(Json(paths))
}

async fn get_path(
    _: Admin,
    State(pool): State<PgPool>,
    Path(PathIdentity { id, path_id }): Path<PathIdentity>,
) -> Result<Json<paths::Registered>> {
    let mut path = paths::list(&pool, id)
        .await
        .map_err(mutation_error)?
        .into_iter()
        .find(|p| p.id == path_id)
        .ok_or(sqlx::Error::RowNotFound)?;
    local_side(&pool, &mut path).await;
    Ok(Json(path))
}

/// Say which side of a folder is read now. This proves the local folder, or
/// takes the proof of the last minutes, and asks nothing of the share.
async fn local_side(pool: &PgPool, path: &mut paths::Registered) {
    if path.local_path.is_none() || path.storage != "smb" {
        return;
    }
    let proof = async {
        let root = volume::Root::load(pool, path.id).await?;
        anyhow::Ok(volume::near(pool, &root).await?)
    };
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(10), proof).await,
        Ok(Ok(_))
    ) {
        return;
    }
    path.local = volume::last_proof(path.id).map(|proof| paths::LocalSide {
        in_use: proof.result.is_ok(),
        checked_at: proof.checked,
        files: proof.result.as_ref().ok().map(|found| found.same),
        reason: proof.result.err().map(|reason| reason.to_string()),
        reason_say: proof.result.err().map(|reason| reason.say()),
    });
}

async fn add_path(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(path): Json<paths::Input>,
) -> Result<(StatusCode, Json<Registered>)> {
    live(&pool, id).await?;
    let path = prepare_new(path).await?;
    let mut tx = pool.begin().await?;
    paths::lock(&mut tx, id).await.map_err(mutation_error)?;
    let path_id = paths::add(&mut tx, id, path)
        .await
        .map_err(mutation_error)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.path_added",
        "library_path",
        path_id,
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Registered { id: path_id })))
}

async fn replace_path(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(PathIdentity { id, path_id }): Path<PathIdentity>,
    Json(path): Json<paths::Input>,
) -> Result<StatusCode> {
    let path = prepare(path).await?;
    let mut tx = pool.begin().await?;
    paths::lock(&mut tx, id).await.map_err(mutation_error)?;
    paths::replace(&mut tx, id, path_id, path)
        .await
        .map_err(mutation_error)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.path_updated",
        "library_path",
        path_id,
    )
    .await?;
    tx.commit().await?;
    crate::smb::forget(path_id);
    volume::forget(path_id);
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_path(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(PathIdentity { id, path_id }): Path<PathIdentity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    paths::lock(&mut tx, id).await.map_err(mutation_error)?;
    paths::delete(&mut tx, id, path_id)
        .await
        .map_err(mutation_error)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.path_deleted",
        "library_path",
        path_id,
    )
    .await?;
    tx.commit().await?;
    crate::smb::forget(path_id);
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let removed = library::remove(&pool, id, Some(actor.0.user))
        .await
        .map_err(mutation_error)?;
    tracing::info!(library_id=%id, job_id=removed.job_id, "queued library removal");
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
    let mut tx = pool.begin().await?;
    let job = library::Scan::asked(id, input.reprobe, input.verify);
    let by = crate::db::By::Account(actor.0.user);
    let job_id = library::actions::request_scan(&pool, &mut tx, by, job)
        .await
        .map_err(mutation_error)?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}

#[derive(Serialize, JsonSchema)]
struct ScansQueued {
    /// One scan job per library. A library with a scan already queued keeps that job.
    job_ids: Vec<i64>,
}

async fn scan_all(
    actor: Admin,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<ScansQueued>)> {
    let mut tx = pool.begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM libraries WHERE removed_at IS NULL ORDER BY id FOR SHARE",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut job_ids = Vec::with_capacity(ids.len());
    for id in ids {
        job_ids.push(
            library::request(&pool, &mut tx, id, false, false)
                .await
                .map_err(mutation_error)?,
        );
    }
    audit(&mut tx, &actor, "scan.all_requested", job_ids.len()).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(ScansQueued { job_ids })))
}

#[derive(Serialize, JsonSchema)]
struct ScansCancelled {
    /// Waiting scans that are now cancelled.
    cancelled: u32,
    /// Running scans that were told to stop.
    stopping: u32,
}

async fn cancel_scans(actor: Admin, State(pool): State<PgPool>) -> Result<Json<ScansCancelled>> {
    let by = crate::db::By::Account(actor.0.user);
    let stopped = library::actions::stop_scans(&pool, by, None)
        .await
        .map_err(ApiError::unavailable)?;
    Ok(Json(ScansCancelled {
        cancelled: stopped.cancelled,
        stopping: stopped.stopping,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "LibraryListPage")]
struct Page {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "HeldFilesConfirmation")]
struct Seen {
    as_of: crate::Timestamp,
    total: i64,
}

async fn held(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(q): Query<Page>,
) -> Result<Json<library::Held>> {
    live(&pool, id).await?;
    library::held_files(&pool, id, limit(q.limit), offset(q.offset, None)?)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn unread(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<library::Unread>> {
    live(&pool, id).await?;
    library::unread_paths(&pool, id)
        .await
        .map(Json)
        .map_err(ApiError::unavailable)
}

async fn confirm_held(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(seen): Json<Seen>,
) -> Result<Json<library::Confirmation>> {
    live(&pool, id).await?;
    let by = crate::db::By::Account(actor.0.user);
    let done = library::actions::confirm_missing(&pool, by, id, seen.as_of, seen.total)
        .await
        .map_err(ApiError::unavailable)?
        .map_err(|refused| match refused {
            library::Refused::Busy => conflict("scan_active"),
            library::Refused::Changed => conflict("list_changed"),
            library::Refused::Unreadable => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "library_folder_unavailable",
            ),
        })?;
    Ok(Json(done))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "MissingFiles")]
struct Missing {
    /// File records with status missing, including sidecars and artwork.
    files: i64,
    /// Movies, episodes, tracks and books with no file left on disk.
    titles: i64,
    /// The titles that removal keeps for their progress, list entries or local edits.
    kept_titles: i64,
    /// The earliest recorded change among the gone titles. A later edit of a title
    /// moves its time forward. Null when no title is gone.
    since: Option<crate::Timestamp>,
}

// A title is gone when it has a missing file and no file that is still on disk.
const GONE: &str = "SELECT e.id,e.changed_at,
        EXISTS(SELECT FROM entity_progress p WHERE p.entity_id=e.id)
        OR EXISTS(SELECT FROM list_items i WHERE i.entity_id=e.id)
        OR EXISTS(SELECT FROM entity_overrides o WHERE o.entity_id=e.id) AS used
    FROM entities e WHERE e.library_id=$1
      AND e.id IN (SELECT m.entity_id FROM library_files f JOIN entity_files m ON m.file_id=f.id
                   WHERE f.library_id=$1 AND f.status='missing' AND NOT EXISTS (SELECT FROM trashed_files t WHERE t.file_id=f.id))
      AND NOT EXISTS (SELECT FROM entity_files m JOIN library_files f ON f.id=m.file_id
                      WHERE m.entity_id=e.id AND f.status<>'missing')";

async fn missing(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Missing>> {
    live(&pool, id).await?;
    let row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH gone AS ({GONE})
         SELECT (SELECT count(*) FROM library_files f WHERE library_id=$1 AND status='missing'
             AND NOT EXISTS (SELECT FROM trashed_files t WHERE t.file_id=f.id)) AS files,
             count(*) AS titles,count(*) FILTER(WHERE used) AS kept_titles,min(changed_at) AS since
         FROM gone"
    )))
    .bind(id)
    .fetch_one(&pool)
    .await?;
    Ok(Json(row))
}

/// What a folder answered: its identity, when it is local, and whether it
/// lists nothing.
struct FolderAnswer {
    root: Uuid,
    identity: Option<String>,
    empty: bool,
}

/// Read every folder of the library. It asks the storage, so never call it
/// inside a transaction that holds a lock.
async fn look_at_folders(pool: &PgPool, id: Uuid) -> Result<Vec<FolderAnswer>> {
    let unavailable = || conflict("library_folder_unavailable");
    let roots = volume::Root::for_library(&mut *pool.acquire().await?, id)
        .await
        .map_err(ApiError::unavailable)?;
    let mut seen = Vec::new();
    for root in roots {
        let read = tokio::time::timeout(Duration::from_secs(20), async {
            let folder = volume::Volume::open(pool, &root, volume::Purpose::Scan).await?;
            let identity = folder.identity().await?;
            let entries = folder.list(std::path::Path::new("")).await?;
            let local = folder.native().is_some();
            Ok::<_, volume::Error>((local.then_some(identity.stable), entries.is_empty()))
        })
        .await;
        let Ok(Ok((identity, empty))) = read else {
            return Err(unavailable());
        };
        seen.push(FolderAnswer {
            root: root.id,
            identity,
            empty,
        });
    }
    Ok(seen)
}

/// Refuse unless every folder was read and is the folder that was scanned.
/// An unplugged disk must never look like deleted files.
async fn check_folders(conn: &mut PgConnection, id: Uuid, seen: &[FolderAnswer]) -> Result<()> {
    let unavailable = || conflict("library_folder_unavailable");
    let roots = volume::Root::for_library(&mut *conn, id)
        .await
        .map_err(ApiError::unavailable)?;
    if roots.is_empty() {
        return Err(unavailable());
    }
    for root in roots {
        // A folder added since the look was not looked at.
        let Some(FolderAnswer {
            identity, empty, ..
        }) = seen.iter().find(|seen| seen.root == root.id)
        else {
            return Err(unavailable());
        };
        if let Some(identity) = identity {
            library::inventory::check_root_identity(conn, root.id, identity)
                .await
                .map_err(|_| unavailable())?;
        }
        // An empty mount point reads without an error.
        if *empty {
            let recorded: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM library_files WHERE library_path_id=$1)",
            )
            .bind(root.id)
            .fetch_one(&mut *conn)
            .await?;
            if recorded {
                return Err(conflict("library_folder_empty"));
            }
        }
    }
    Ok(())
}

#[derive(Serialize, JsonSchema)]
struct MissingRemoved {
    removed_files: u64,
    /// Missing files kept because a bookmark or queued chapter points at them.
    kept_files: i64,
    removed_titles: u64,
    /// Titles kept, and hidden, for their progress, list entries, local edits or kept files.
    kept_titles: u64,
    /// Seasons, series, albums and artists that had no title left.
    removed_groups: u64,
}

async fn remove_missing(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<MissingRemoved>> {
    live(&pool, id).await?;
    // The storage may take long to answer, so before the library is locked.
    let seen = look_at_folders(&pool, id).await?;
    let mut tx = pool.begin().await?;
    // Holds off scans and path changes until the removal commits.
    paths::lock(&mut tx, id).await.map_err(mutation_error)?;
    check_folders(&mut tx, id, &seen).await?;
    let gone: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH gone AS ({GONE}) SELECT id FROM gone"
    )))
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // A song's chosen file must not keep it: playback takes another file.
    sqlx::query(
        "UPDATE list_items i SET bookmark_file_id=NULL FROM entities e, library_files f
         WHERE e.id=i.entity_id AND e.kind='track' AND f.id=i.bookmark_file_id
           AND f.library_id=$1 AND f.status='missing'
           AND NOT EXISTS (SELECT FROM trashed_files t WHERE t.file_id=f.id)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // Deleting a bookmarked file or chapter would cascade into the account's list.
    let removed_files = sqlx::query(
        "DELETE FROM library_files f WHERE f.library_id=$1 AND f.status='missing'
           -- What lies in the trash can still come back.
           AND NOT EXISTS (SELECT FROM trashed_files t WHERE t.file_id=f.id)
           AND NOT EXISTS (SELECT FROM list_items i WHERE i.bookmark_file_id=f.id)
           AND NOT EXISTS (SELECT FROM file_segments s JOIN list_items i
                           ON i.bookmark_chapter_id=s.chapter_ref WHERE s.file_id=f.id)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let kept_files = sqlx::query_scalar(
        "SELECT count(*) FROM library_files f WHERE library_id=$1 AND status='missing'
           AND NOT EXISTS (SELECT FROM trashed_files t WHERE t.file_id=f.id)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    // Delete the titles first, then each parent that they leave without children.
    let delete = "DELETE FROM entities e WHERE e.id=ANY($1)
           AND NOT EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id)
           AND NOT EXISTS (SELECT FROM entity_files m WHERE m.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM entity_progress p WHERE p.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM list_items i WHERE i.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM music_credits m WHERE m.artist_id=e.id)
         RETURNING e.parent_id";
    let mut parents: Vec<Option<Uuid>> = sqlx::query_scalar(delete)
        .bind(&gone)
        .fetch_all(&mut *tx)
        .await?;
    let removed_titles = parents.len() as u64;
    let mut removed_groups = 0;
    loop {
        let mut next: Vec<Uuid> = parents.into_iter().flatten().collect();
        next.sort_unstable();
        next.dedup();
        if next.is_empty() {
            break;
        }
        parents = sqlx::query_scalar(delete)
            .bind(&next)
            .fetch_all(&mut *tx)
            .await?;
        removed_groups += parents.len() as u64;
    }
    crate::http::notify_catalog_reset(&mut tx, id).await?;
    audit(&mut tx, &actor, "library.missing_removed", id).await?;
    tx.commit().await?;
    Ok(Json(MissingRemoved {
        removed_files,
        kept_files,
        removed_titles,
        kept_titles: gone.len() as u64 - removed_titles,
        removed_groups,
    }))
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct DeferredProbeOptions {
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
    let mut tx = pool.begin().await?;
    let media: bool = sqlx::query_scalar(
        "SELECT kind<>'books' FROM libraries WHERE id=$1 AND removed_at IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !media {
        return Err(invalid());
    }
    let job_id = library::deferred::enqueue(&pool, &mut tx, id, limit)
        .await
        .map_err(ApiError::unavailable)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "probe.requested",
        "river_job",
        job_id,
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}

async fn markers(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Queued>)> {
    let mut tx = pool.begin().await?;
    let eligible: bool = sqlx::query_scalar(
        "SELECT kind IN ('tv','anime','movies') FROM libraries
         WHERE id=$1 AND removed_at IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !eligible {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "video_library_required",
        ));
    }
    let job_id = library::markers::queue(&pool, &mut tx, id)
        .await
        .map_err(ApiError::unavailable)?;
    library::audit(
        &mut tx,
        Some(actor.0.user),
        "library.markers",
        "library",
        id,
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Queued { job_id })))
}

#[derive(Deserialize, JsonSchema)]
struct IssueFilter {
    scope: Option<String>,
    q: Option<String>,
    library_path_id: Option<Uuid>,
    offset: Option<i64>,
    include_total: Option<bool>,
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Issue {
    id: Uuid,
    library_path_id: Uuid,
    path: String,
    #[schemars(extend("enum" = ["primary", "extra", "sidecar", "artwork"]))]
    class: String,
    #[schemars(extend("enum" = ["ok", "missing", "error", "encrypted"]))]
    status: String,
    issue: Option<String>,
    missing: bool,
}

async fn issues(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(q): Query<IssueFilter>,
) -> Result<List<Issue>> {
    live(&pool, id).await?;
    let scope = match q.scope.as_deref().unwrap_or("all") {
        "all" => "(f.status<>'ok' OR f.last_error IS NOT NULL)",
        "missing" => "f.status='missing'",
        "inspection" => "f.status IN ('error','encrypted')",
        "unresolved" => "f.status='ok' AND f.last_error IS NOT NULL AND f.class<>'sidecar'",
        "sidecars" => "f.status<>'missing' AND f.class='sidecar' AND f.last_error IS NOT NULL",
        _ => return Err(invalid()),
    };
    let term = q.q.as_deref().unwrap_or_default().trim();
    if term.len() > 512 || term.chars().any(char::is_control) {
        return Err(invalid());
    }
    let filters = |builder: &mut sqlx::QueryBuilder<sqlx::Postgres>| {
        builder.push(" FROM library_files f JOIN library_paths p ON p.id=f.library_path_id WHERE p.library_id=")
            .push_bind(id).push(" AND ").push(scope);
        if let Some(path_id) = q.library_path_id {
            builder.push(" AND f.library_path_id=").push_bind(path_id);
        }
        if !term.is_empty() {
            builder
                .push(" AND strpos(lower(f.path),lower(")
                .push_bind(term.to_owned())
                .push("))>0");
        }
    };
    let total = if q.include_total == Some(true) {
        let mut builder = sqlx::QueryBuilder::new("SELECT count(*)");
        filters(&mut builder);
        Some(builder.build_query_scalar().fetch_one(&pool).await?)
    } else {
        None
    };
    let mut builder = sqlx::QueryBuilder::new(
        "SELECT f.id,f.library_path_id,f.path,f.class,f.status,f.last_error issue,f.status='missing' missing",
    );
    filters(&mut builder);
    builder
        .push(" ORDER BY f.library_path_id,f.id LIMIT ")
        .push_bind(limit(q.limit))
        .push(" OFFSET ")
        .push_bind(offset(q.offset, None)?);
    Ok(page(
        builder.build_query_as().fetch_all(&pool).await?,
        total,
    ))
}

#[derive(Deserialize, JsonSchema)]
struct ScanFilter {
    offset: Option<i64>,
    include_total: Option<bool>,
    library_id: Option<Uuid>,
    /// The job ID that a scan request returned.
    job_id: Option<i64>,
    active: Option<bool>,
    before: Option<Uuid>,
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Attempt {
    id: Uuid,
    library_id: Uuid,
    library: String,
    started_at: crate::Timestamp,
    finished_at: Option<crate::Timestamp>,
    #[schemars(extend("enum" = ["completed", "failed", "cancelled", "interrupted", null]))]
    outcome: Option<String>,
    added_count: i64,
    changed_count: i64,
    missing_count: i64,
    failed_count: i64,
    summary: Option<String>,
    /// The numbers in `summary`. Null when it is a code or missing.
    #[sqlx(rename = "summary", try_from = "Option<String>")]
    summary_counts: crate::library::SummaryCounts,
    /// The scan has not finished and no live process holds it: it goes on by
    /// itself.
    waiting: bool,
    /// Top folders saved by this scan, of those listed so far. Network paths only.
    folders_done: Option<i64>,
    folders_total: Option<i64>,
    last_folder_at: Option<crate::Timestamp>,
}

/// Progress of an unfinished scan `r` over its saved top folders.
const PROGRESS: &str = ",
    r.finished_at IS NULL AND r.job_key IS NOT NULL AND NOT EXISTS (
        SELECT FROM river_job j JOIN pg_locks k ON k.locktype='advisory' AND k.objsubid=1 AND k.granted
          AND ((k.classid::bigint<<32)|k.objid::bigint)
              =hashtextextended('heya:worker:'||j.attempted_by[array_length(j.attempted_by,1)],0)
        WHERE j.id=r.job_key AND j.state='running') AS waiting,
    f.done AS folders_done,f.total AS folders_total,f.latest AS last_folder_at";
const FOLDERS: &str = " LEFT JOIN LATERAL (
        SELECT count(*) FILTER (WHERE c.settled_job=r.job_key) AS done,count(*) AS total,
            max(c.settled_at) FILTER (WHERE c.settled_job=r.job_key) AS latest
        FROM library_paths p JOIN scan_checkpoints c ON c.library_path_id=p.id
        WHERE r.finished_at IS NULL AND p.library_id=r.library_id
          AND c.relative_path='' AND c.branch_path<>''
        HAVING count(*)>0
    ) f ON true";

/// The columns of an [`Attempt`], before its progress.
const ATTEMPT: &str =
    "SELECT r.id,r.library_id,l.name library,r.started_at,r.finished_at,r.outcome,
            r.added_count,r.changed_count,r.missing_count,r.failed_count,r.summary";

/// The latest scan of a library, with its progress.
async fn last_scan(pool: &PgPool, library: Uuid) -> sqlx::Result<Option<Attempt>> {
    let mut builder = sqlx::QueryBuilder::new(ATTEMPT);
    builder.push(PROGRESS);
    builder.push(" FROM task_runs r JOIN libraries l ON l.id=r.library_id");
    builder.push(FOLDERS);
    builder.push(" WHERE r.task='library_scan' AND r.library_id=");
    builder.push_bind(library);
    builder.push(" ORDER BY r.started_at DESC,r.id LIMIT 1");
    builder.build_query_as().fetch_optional(pool).await
}

/// The latest scan of each library that has one, for `library scan-status`.
pub(crate) async fn latest_scans(pool: &PgPool) -> sqlx::Result<impl Serialize + use<>> {
    let libraries: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM libraries WHERE removed_at IS NULL ORDER BY name")
            .fetch_all(pool)
            .await?;
    let mut scans = Vec::new();
    for id in libraries {
        scans.extend(last_scan(pool, id).await?);
    }
    Ok(scans)
}

/// The scans that have not finished, with their progress.
pub(super) async fn unfinished(pool: &PgPool) -> sqlx::Result<Vec<Attempt>> {
    let mut builder = sqlx::QueryBuilder::new(ATTEMPT);
    builder.push(PROGRESS);
    builder.push(" FROM task_runs r JOIN libraries l ON l.id=r.library_id");
    builder.push(FOLDERS);
    builder.push(
        " WHERE l.removed_at IS NULL AND r.task='library_scan' AND r.finished_at IS NULL
          ORDER BY r.started_at DESC,r.id DESC",
    );
    builder.build_query_as().fetch_all(pool).await
}

async fn scans(
    _: Admin,
    State(pool): State<PgPool>,
    Query(q): Query<ScanFilter>,
) -> Result<List<Attempt>> {
    let narrow = |builder: &mut sqlx::QueryBuilder<sqlx::Postgres>| {
        if let Some(id) = q.library_id {
            builder.push(" AND r.library_id=").push_bind(id);
        }
        if let Some(id) = q.job_id {
            builder.push(" AND r.job_key=").push_bind(id);
        }
        if q.active == Some(true) {
            builder.push(" AND r.finished_at IS NULL");
        }
    };
    let total = if q.include_total == Some(true) {
        let mut builder = sqlx::QueryBuilder::new(
            "SELECT count(*) FROM task_runs r JOIN libraries l ON l.id=r.library_id
             WHERE l.removed_at IS NULL AND r.task='library_scan'",
        );
        narrow(&mut builder);
        Some(builder.build_query_scalar().fetch_one(&pool).await?)
    } else {
        None
    };
    let mut builder = sqlx::QueryBuilder::new(ATTEMPT);
    builder.push(PROGRESS);
    builder.push(" FROM task_runs r JOIN libraries l ON l.id=r.library_id");
    builder.push(FOLDERS);
    builder.push(" WHERE l.removed_at IS NULL AND r.task='library_scan'");
    narrow(&mut builder);
    if let Some(before) = q.before {
        builder
            .push(" AND (r.started_at,r.id)<(SELECT started_at,id FROM task_runs WHERE id=")
            .push_bind(before)
            .push(")");
        if q.offset.unwrap_or_default() != 0 {
            return Err(invalid());
        }
    }
    builder
        .push(" ORDER BY r.started_at DESC,r.id DESC LIMIT ")
        .push_bind(limit(q.limit))
        .push(" OFFSET ")
        .push_bind(offset(q.offset, None)?);
    Ok(page(
        builder.build_query_as().fetch_all(&pool).await?,
        total,
    ))
}
