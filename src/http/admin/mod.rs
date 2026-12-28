//! Admin permissions never imply library access. Every operation authenticates
//! an ordinary session first and checks the account's current role.
mod accounts;
mod acoustid;
mod addresses;
mod ai;
mod apps;
mod cards;
mod casting;
mod certificate;
mod clean_up;
mod dashboard;
mod database;
mod devices;
mod domain;
mod engine;
mod folders;
mod history;
mod inventory;
mod libraries;
mod metadata;
mod music_steps;
mod network;
pub(crate) use metadata::{accept_sure, remember_rule, sort_reviews};
pub(crate) use system::measure_folders;
mod operations;
mod requests;
mod router;
pub(crate) use libraries::latest_scans;
pub(crate) use operations::queue_states;
mod sample;
mod secure;
mod short_songs;
mod stream_limits;
mod subtitles;
mod support;
mod system;
mod translation;
#[cfg(unix)]
mod trash;
mod unmeasured_songs;

use aide::{
    OperationInput,
    axum::{
        ApiRouter,
        routing::{delete_with, get_with, patch_with, post_with, put_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    extract::{FromRequestParts, Path, Query, State},
    http::{StatusCode, request::Parts},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    ApiError, Problem,
    client::{Identity, Session, SignedIn, hidden},
};

pub(super) use system::record_load;

type Result<T> = std::result::Result<T, ApiError>;
pub(super) struct Admin(pub Session);

impl OperationInput for Admin {}
impl FromRequestParts<PgPool> for Admin {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self> {
        let session = Session::from_request_parts(parts, pool).await?;
        if !session.admin {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "admin_required"));
        }
        Ok(Self(session))
    }
}

/// An administrator, or an account that may edit metadata. The routes of one
/// item take it, and ask [`Editor::item`] for the item first.
struct Editor(Session);

impl OperationInput for Editor {}
impl FromRequestParts<PgPool> for Editor {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self> {
        let session = Session::from_request_parts(parts, pool).await?;
        if !session.rights.permissions.may_edit_metadata {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "edit_not_allowed"));
        }
        Ok(Self(session))
    }
}

impl Editor {
    /// The acting account, once the item is one that it may edit.
    async fn item(&self, pool: &PgPool, id: uuid::Uuid) -> Result<uuid::Uuid> {
        if !crate::rights::may_edit(pool, &self.0.rights, id).await? {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
        }
        Ok(self.0.user)
    }
}

/// An administrator with a password sign-in. Every account and session route
/// takes this, so that an API token cannot manage accounts.
pub(super) struct AccountAdmin(pub(super) Admin);

impl OperationInput for AccountAdmin {}
impl FromRequestParts<PgPool> for AccountAdmin {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, pool: &PgPool) -> Result<Self> {
        let SignedIn(session) = SignedIn::from_request_parts(parts, pool).await?;
        if !session.admin {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "admin_required"));
        }
        Ok(Self(Admin(session)))
    }
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}
fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

pub(super) fn errors<'a, const N: u16>(
    op: TransformOperation<'a>,
    codes: &[&str],
) -> TransformOperation<'a> {
    op.response_with::<N, Json<Problem>, _>(|mut r| {
        r.inner()
            .extensions
            .insert("x-error-codes".into(), serde_json::json!(codes));
        r.description(&format!("Problem codes include {}.", codes.join(", ")))
    })
}

pub(super) fn admin<'a>(op: TransformOperation<'a>, id: &'static str) -> TransformOperation<'a> {
    let op = op
        .id(id)
        .security_requirement("session")
        .tag("Administration");
    let op = errors::<401>(op, &["invalid_session"]);
    let op = errors::<403>(
        op,
        match id {
            "adminAddLibrary" | "adminConfigureLibrary" => &["admin_required", "root_not_allowed"],
            "adminUsers"
            | "adminCreateUser"
            | "adminChangeUser"
            | "adminDeleteUser"
            | "adminSessions"
            | "adminRevokeSession"
            | "adminAddServiceServer"
            | "adminChangeServiceServer"
            | "adminRemoveServiceServer"
            | "adminSetAi"
            | "adminSetAiKey"
            | "adminRemoveAiKey" => &["admin_required", "sign_in_required"],
            _ => &["admin_required"],
        },
    );
    let mut op = errors::<503>(op, &["service_unavailable"]);
    if !matches!(
        id,
        "adminQueues"
            | "adminUsers"
            | "adminSchedules"
            | "adminResources"
            | "adminDiagnostics"
            | "adminOverview"
            | "adminHardware"
            | "adminSessions"
            | "adminRoots"
            | "adminLibraries"
            | "adminPlayback"
            | "adminSonic"
            | "adminLoad"
            | "adminStorage"
            | "adminScanAllLibraries"
            | "adminCancelScans"
            | "adminDatabase"
            | "adminVacuumDatabase"
            | "adminVideoCache"
            | "adminClearVideoCache"
            | "adminConversions"
            | "adminPreviews"
            | "adminMusicAnalysis"
            | "adminMarkers"
            | "adminDownloadModels"
            | "adminWorkWindows"
            | "adminWork"
            | "adminLogLevel"
            | "adminSupportBundle"
            | "adminJellyfin"
            | "adminNetwork"
            | "adminServerAddresses"
            | "adminCertificate"
            | "adminRemoveCertificate"
            | "adminDomain"
            | "adminRemoveDomain"
            | "adminRemoveCloudflare"
    ) {
        op = errors::<400>(
            op,
            if id == "adminQueueSonic" {
                &["invalid_input", "music_library_required"]
            } else if id == "adminDetectMarkers" || id == "adminConfigureLibrary" {
                &["invalid_input", "episode_library_required"]
            } else if id == "adminChangeUser" {
                &["invalid_input", "admin_limit"]
            } else if id == "adminSetNetwork" {
                &["invalid_input", "invalid_network", "too_many"]
            } else if id == "adminSetDomain" {
                &[
                    "invalid_input",
                    "invalid_domain",
                    "terms_not_agreed",
                    "other_zone",
                ]
            } else if id == "adminSetCloudflare" {
                &[
                    "invalid_input",
                    "invalid_home_address",
                    "token_refused",
                    "token_too_wide",
                    "token_lost",
                    "zone_not_found",
                    "other_zone",
                ]
            } else if id == "adminSetCertificate" {
                &[
                    "invalid_input",
                    "invalid_certificate",
                    "invalid_key",
                    "key_encrypted",
                    "key_mismatch",
                    "certificate_expired",
                ]
            } else if id == "adminSetRouterPort" {
                &["invalid_input", "invalid_port", "invalid_address"]
            } else if id == "adminTryPort" {
                &["invalid_input", "invalid_port"]
            } else if id == "adminSetServerAddresses" {
                &["invalid_input", "invalid_address", "too_many"]
            } else {
                &["invalid_input"]
            },
        );
    }
    if matches!(
        id,
        "adminPauseQueue"
            | "adminJob"
            | "adminJobAction"
            | "adminSetSchedule"
            | "adminRunTask"
            | "adminChangeUser"
            | "adminDeleteUser"
            | "adminRevokeSession"
            | "adminConfigureLibrary"
            | "adminDeleteLibrary"
            | "adminStartScan"
            | "adminDetectMarkers"
            | "adminLookup"
            | "adminReviewFields"
            | "adminReviewDecision"
            | "adminRefreshItem"
            | "adminRefreshLibrary"
            | "adminRetryLookup"
            | "adminSelectLookup"
            | "adminUndoReview"
            | "adminQueueSonic"
            | "adminStopPlayback"
            | "adminCommandPlayback"
            | "adminLibraryIssues"
            | "adminMissingFiles"
            | "adminRemoveMissingFiles"
            | "adminSetWorkWindow"
            | "adminClearWorkWindow"
    ) {
        op = errors::<404>(op, &["not_found"]);
    }
    if matches!(id, "adminCreateUser" | "adminChangeUser") {
        op = errors::<429>(op, &["busy"]);
    }
    let conflicts: &[&str] = match id {
        "adminCreateUser" | "adminAddLibrary" => &["already_exists"],
        "adminChangeUser" => &["cannot_remove_own_admin_access", "clears_limits"],
        "adminDeleteUser" => &["cannot_remove_own_admin_access"],
        "adminConfigureLibrary" => &["already_exists", "scan_active", "network_watch_unsupported"],
        "adminDeleteLibrary" => &["scan_active"],
        "adminReviewDecision" => &[
            "review_changed",
            "title_unchanged",
            "match_busy_or_disabled",
            "fingerprint_unavailable",
            "missing_lookup_evidence",
            "numbered_season_required",
            "absolute_positions_required",
        ],
        "adminRefreshItem" => &["match_required", "enrichment_disabled"],
        "adminRefreshLibrary" => &["enrichment_disabled"],
        "adminRetryLookup" => &["not_retryable", "enrichment_disabled"],
        "adminSelectLookup" => &["invalid_candidate", "enrichment_disabled", "undo_taken"],
        "adminUndoReview" => &["undo_taken"],
        "adminRunTask" => &["task_active"],
        "adminCommandPlayback" => &["player_unreachable"],
        "adminRemoveMissingFiles" => &[
            "scan_active",
            "library_folder_unavailable",
            "library_folder_empty",
        ],
        "adminVacuumDatabase" => &["vacuum_running"],
        "adminTryPort" => &["check_running", "offline", "no_domain"],
        "adminSetCloudflare" => &["no_domain", "name_taken"],
        "adminSetNetwork" | "adminSetServerAddresses" => &["changed_meanwhile"],
        "adminSetSecureConnections" => &["https_missing", "you_use_http"],
        "adminSetRouterPort" => &["not_ready"],
        "adminJobAction" => &["run_schedule_again", "not_retryable", "job_finalized"],
        _ => &[],
    };
    if !conflicts.is_empty() {
        op = errors::<409>(op, conflicts);
    }
    op
}

pub(super) async fn audit(
    conn: &mut PgConnection,
    actor: &Admin,
    action: &'static str,
    subject: impl ToString,
) -> Result<()> {
    crate::db::audit(conn, Some(actor.0.user), action, subject).await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "RecordsPage")]
struct Page {
    /// Return records older than this numeric ID.
    before: Option<i64>,
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
    /// Defaults to 50. Maximum 200.
    limit: Option<i64>,
}

fn limit(size: Option<i64>) -> i64 {
    size.unwrap_or(50).clamp(1, 200)
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    let routes = ApiRouter::new()
        .api_route(
            "/v1/admin/hardware",
            get_with(hardware, |op| {
                admin(op, "adminHardware")
                    .summary("Inspect device candidates, measured pipelines and current load")
                    .response::<200, Json<crate::accelerator::Diagnostics>>()
            }),
        )
        .merge(dashboard::routes())
        .merge(database::routes())
        .merge(engine::routes())
        .merge(folders::routes())
        .merge(accounts::routes())
        .merge(apps::routes())
        .merge(cards::routes())
        .merge(history::routes())
        .merge(inventory::routes())
        .merge(libraries::routes())
        .merge(operations::routes())
        .merge(sample::routes())
        .merge(clean_up::routes())
        .merge(short_songs::routes())
        .merge(unmeasured_songs::routes())
        .merge(stream_limits::routes())
        .merge(subtitles::routes())
        .merge(acoustid::routes())
        .merge(support::routes())
        .merge(metadata::routes())
        .merge(music_steps::routes())
        .merge(network::routes())
        .merge(addresses::routes())
        .merge(casting::routes())
        .merge(devices::routes())
        .merge(certificate::routes())
        .merge(domain::routes())
        .merge(secure::routes())
        .merge(router::routes())
        .merge(system::routes())
        .merge(translation::routes())
        .merge(ai::routes())
        .merge(requests::routes());
    #[cfg(unix)]
    let routes = routes.merge(trash::routes());
    routes
}

async fn hardware(_: Admin) -> Json<crate::accelerator::Diagnostics> {
    Json(crate::accelerator::diagnostics().await)
}

type List<T> = (axum::http::HeaderMap, Json<Vec<T>>);
fn page<T>(items: Vec<T>, total: Option<i64>) -> List<T> {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(total) = total {
        headers.insert("x-total-count", total.into());
    }
    (headers, Json(items))
}

fn offset(skip: Option<i64>, before: Option<i64>) -> Result<i64> {
    let skip = skip.unwrap_or_default();
    if skip < 0 || (skip != 0 && before.is_some()) {
        return Err(invalid());
    }
    Ok(skip)
}
fn total_header<T>(
    mut r: aide::transform::TransformResponse<'_, T>,
) -> aide::transform::TransformResponse<'_, T> {
    r.inner().headers.insert("X-Total-Count".into(),serde_json::from_value(serde_json::json!({
        "description":"Number of filtered records before paging. Request with include_total=true.",
        "schema":{"type":"integer","format":"int64","minimum":0}
    })).expect("valid count header"));
    r
}
