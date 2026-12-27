//! Limits for the players of all accounts.
use super::*;
use crate::rights::ServerLimits;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/stream-limits",
        get_with(read, |op| {
            admin(op, "adminStreamLimits")
                .summary("Show the limits for players outside the home networks and for long pauses")
                .response::<200, Json<ServerLimits>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetStreamLimits")
                .summary("Replace the limits for players outside the home networks and for long pauses")
                .description("An account can have its own limits outside, and administrators have none. A stricter limit ends what plays outside.")
                .response::<200, Json<ServerLimits>>()
        }),
    )
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<ServerLimits>> {
    let mut conn = pool.acquire().await?;
    Ok(Json(crate::rights::server_limits(&mut conn, false).await?))
}

async fn change(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<ServerLimits>,
) -> Result<Json<ServerLimits>> {
    if !input.valid() {
        return Err(invalid());
    }
    let mut tx = pool.begin().await?;
    crate::rights::set_server_limits(&mut tx, input).await?;
    audit(&mut tx, &actor, "stream_limits.configured", "stream_limits").await?;
    tx.commit().await?;
    Ok(Json(input))
}
