//! The APIs for apps of other servers.

use aide::axum::routing::ApiMethodRouter;

use super::*;
use crate::http::{apps::Switch, jellyfin, mcp, subsonic};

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
        .api_route(
            "/v1/admin/apps/mcp",
            route(&mcp::SWITCH, "MCP", ["adminMcp", "adminSetMcp"]),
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
        move |actor: AccountAdmin, state: State<PgPool>, input: Json<SetCompatibleApps>| {
            change(actor, state, input, switch)
        },
        |op| {
            admin(op, ids[1])
                .summary(&format!("Let {name} apps use this server, or stop them"))
                .description("Turning it off ends what the apps are playing. Their sign-ins stay.")
                .response::<200, Json<CompatibleApps>>()
        },
    )
}

#[derive(Serialize, JsonSchema)]
struct CompatibleApps {
    enabled: bool,
    /// Apps that are signed in now. For MCP, the personal tokens that an app has
    /// used with it.
    sign_ins: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetCompatibleApps {
    enabled: bool,
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    switch: &'static Switch,
) -> Result<Json<CompatibleApps>> {
    let sign_ins = sqlx::query_scalar(
        "SELECT count(*) FROM account_sessions
         WHERE (app=$1 OR ($1='mcp' AND api_token AND used_by IS NOT NULL))
           AND revoked_at IS NULL AND expires_at>now()",
    )
    .bind(switch.app)
    .fetch_one(&pool)
    .await?;
    Ok(Json(CompatibleApps {
        enabled: switch.enabled(&pool).await?,
        sign_ins,
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetCompatibleApps>,
    switch: &'static Switch,
) -> Result<Json<CompatibleApps>> {
    let mut tx = pool.begin().await?;
    switch.set(&mut tx, input.enabled).await?;
    let action = match (switch.app, input.enabled) {
        ("jellyfin", true) => "jellyfin.enabled",
        ("jellyfin", false) => "jellyfin.disabled",
        ("mcp", true) => "mcp.enabled",
        ("mcp", false) => "mcp.disabled",
        (_, true) => "subsonic.enabled",
        (_, false) => "subsonic.disabled",
    };
    audit(&mut tx, &actor, action, switch.app).await?;
    tx.commit().await?;
    read(actor, State(pool), switch).await
}
