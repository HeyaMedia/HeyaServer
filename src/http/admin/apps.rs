//! The APIs for apps of other servers.

use aide::axum::routing::ApiMethodRouter;
use axum::response::{IntoResponse, Response};

use super::*;
use crate::http::{apps::Switch, jellyfin, subsonic};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/apps/jellyfin",
            route(
                &jellyfin::SWITCH,
                "Jellyfin",
                ["adminJellyfin", "adminSetJellyfin"],
            ),
        )
        .api_route(
            "/v1/admin/apps/subsonic",
            route(
                &subsonic::SWITCH,
                "Subsonic",
                ["adminSubsonic", "adminSetSubsonic"],
            ),
        )
}

fn route(switch: &'static Switch, name: &str, ids: [&'static str; 2]) -> ApiMethodRouter<PgPool> {
    get_with(
        move |actor: Admin, state: State<PgPool>| read(actor, state, switch),
        |op| {
            admin(op, ids[0])
                .summary(&format!("Show whether {name} apps can use this server"))
                .response::<200, Json<CompatibleApps>>()
        },
    )
    .put_with(
        move |actor: Admin, state: State<PgPool>, input: Json<SetCompatibleApps>| {
            change(actor, state, input, switch)
        },
        |op| {
            admin(op, ids[1])
                .summary(&format!("Let {name} apps use this server, or stop them"))
                .description(
                    "Turning it off ends what the apps are playing. Their sign-ins stay. \
                     Turning it on is refused with `not_ready` while `missing` has entries.",
                )
                .response::<200, Json<CompatibleApps>>()
                .response::<409, Json<NotReady>>()
        },
    )
}

#[derive(Serialize, JsonSchema)]
struct CompatibleApps {
    enabled: bool,
    /// What Heya still lacks. The setting cannot be turned on until this is empty.
    missing: &'static [&'static str],
    /// Apps that are signed in now.
    sign_ins: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetCompatibleApps {
    enabled: bool,
}

#[derive(Serialize, JsonSchema)]
struct NotReady {
    /// Always `not_ready`.
    code: &'static str,
    missing: &'static [&'static str],
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    switch: &'static Switch,
) -> Result<Json<CompatibleApps>> {
    let sign_ins = sqlx::query_scalar(
        "SELECT count(*) FROM account_sessions
         WHERE app=$1 AND revoked_at IS NULL AND expires_at>now()",
    )
    .bind(switch.app)
    .fetch_one(&pool)
    .await?;
    Ok(Json(CompatibleApps {
        enabled: switch.enabled(&pool).await?,
        missing: switch.missing,
        sign_ins,
    }))
}

async fn change(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<SetCompatibleApps>,
    switch: &'static Switch,
) -> Result<Response> {
    if input.enabled && !switch.missing.is_empty() {
        let answer = NotReady {
            code: "not_ready",
            missing: switch.missing,
        };
        return Ok((StatusCode::CONFLICT, Json(answer)).into_response());
    }
    let mut tx = pool.begin().await?;
    switch.set(&mut tx, input.enabled).await?;
    let action = match (switch.app, input.enabled) {
        ("jellyfin", true) => "jellyfin.enabled",
        ("jellyfin", false) => "jellyfin.disabled",
        (_, true) => "subsonic.enabled",
        (_, false) => "subsonic.disabled",
    };
    audit(&mut tx, &actor, action, switch.app).await?;
    tx.commit().await?;
    Ok(read(actor, State(pool), switch).await?.into_response())
}
