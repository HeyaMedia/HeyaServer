//! The APIs for apps of other servers.

use axum::response::{IntoResponse, Response};

use super::*;
use crate::http::jellyfin::{enabled, missing, set};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/apps/jellyfin",
        get_with(read, |op| {
            admin(op, "adminJellyfin")
                .summary("Show whether Jellyfin apps can use this server")
                .response::<200, Json<JellyfinApps>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetJellyfin")
                .summary("Let Jellyfin apps use this server, or stop them")
                .description(
                    "Turning it off ends what the apps are playing. Their sign-ins stay. \
                     Turning it on is refused with `not_ready` while `missing` has entries.",
                )
                .response::<200, Json<JellyfinApps>>()
                .response::<409, Json<NotReady>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct JellyfinApps {
    enabled: bool,
    /// What Heya still lacks. The setting cannot be turned on until this is empty.
    missing: &'static [&'static str],
    /// Apps that are signed in now.
    sign_ins: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetJellyfinApps {
    enabled: bool,
}

#[derive(Serialize, JsonSchema)]
struct NotReady {
    /// Always `not_ready`.
    code: &'static str,
    missing: &'static [&'static str],
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<JellyfinApps>> {
    let sign_ins = sqlx::query_scalar(
        "SELECT count(*) FROM account_sessions
         WHERE app='jellyfin' AND revoked_at IS NULL AND expires_at>now()",
    )
    .fetch_one(&pool)
    .await?;
    Ok(Json(JellyfinApps {
        enabled: enabled(&pool).await?,
        missing: missing(),
        sign_ins,
    }))
}

async fn change(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<SetJellyfinApps>,
) -> Result<Response> {
    if input.enabled && !missing().is_empty() {
        let answer = NotReady {
            code: "not_ready",
            missing: missing(),
        };
        return Ok((StatusCode::CONFLICT, Json(answer)).into_response());
    }
    let mut tx = pool.begin().await?;
    set(&mut tx, input.enabled).await?;
    let action = if input.enabled {
        "jellyfin.enabled"
    } else {
        "jellyfin.disabled"
    };
    audit(&mut tx, &actor, action, "jellyfin").await?;
    tx.commit().await?;
    Ok(read(actor, State(pool)).await?.into_response())
}
