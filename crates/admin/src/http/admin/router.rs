//! The port that the router at home forwards to this server.
use std::net::Ipv4Addr;

use rand_core::{OsRng, RngCore};

use super::*;
use crate::http::{
    router::{self, Missing, Problem as Trouble, Way},
    server,
};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network/router",
        get_with(read, |op| {
            admin(op, "adminRouterPort")
                .summary("Show the port that the router forwards")
                .response::<200, Json<RouterPort>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetRouterPort")
                .summary("Open or close a port at the router")
                .description("Asks the router with PCP, NAT-PMP or UPnP. It works in the background: read again until `open` or `problem` is set. `not_ready` means that something in `missing` has to be right first. When that changes later, Heya closes the port. The router forwards for one hour at a time, and Heya renews it.")
                .response::<200, Json<RouterPort>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct RouterPort {
    enabled: bool,
    /// The port on the internet that was asked for.
    outside_port: u16,
    /// Where the router sends the connections. Null means `found`.
    inside_address: Option<String>,
    inside_port: Option<u16>,
    /// The address and port of this server at home, as far as it knows.
    found: Option<String>,
    /// The server runs in a container, whose network mostly keeps the question
    /// to the router inside.
    contained: bool,
    /// What has to be right before the port opens.
    missing: Vec<Missing>,
    open: Option<OpenPort>,
    /// Why the port is not open, or why nobody gets through.
    problem: Option<Trouble>,
}

#[derive(Serialize, JsonSchema)]
struct OpenPort {
    way: Way,
    /// The port that the router gave. It can differ from the one asked for.
    port: u16,
    /// The address of the router on the internet, when it says so.
    address: Option<String>,
    until: crate::Timestamp,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetRouterPort {
    enabled: bool,
    /// 443, or from 1024 to 65535.
    outside_port: u16,
    /// An IPv4 address at home. Null means what the server finds itself.
    inside_address: Option<String>,
    inside_port: Option<u16>,
}

fn port(value: i32) -> u16 {
    u16::try_from(value).unwrap_or_default()
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<RouterPort>> {
    let row = router::row(&pool).await?;
    let missing = router::missing(
        &pool,
        row.as_ref().is_some_and(|row| row.inside_address.is_some()),
    )
    .await
    .map_err(ApiError::unavailable)?;
    let found = router::inside(&pool).await.map_err(ApiError::unavailable)?;
    let row = row.as_ref();
    let enabled = row.is_some_and(|row| row.enabled);
    let open = row.and_then(|row| {
        Some(OpenPort {
            way: row.way()?,
            port: port(row.made_outside_port?),
            address: row.made_address.clone(),
            until: row.made_until?,
        })
    });
    Ok(Json(RouterPort {
        enabled,
        outside_port: row.map_or(443, |row| port(row.outside_port)),
        inside_address: row.and_then(|row| row.inside_address.clone()),
        inside_port: row.and_then(|row| row.inside_port).map(port),
        found: found.ok().map(|(ip, port)| format!("{ip}:{port}")),
        contained: server::contained(),
        missing,
        open: open.filter(|open| open.until > chrono::Utc::now()),
        problem: row
            .filter(|_| enabled)
            .and_then(|row| Trouble::named(row.problem.as_deref()?)),
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetRouterPort>,
) -> Result<Json<RouterPort>> {
    let wrong = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    // Other services of a home use the ports below, and nobody expects Heya there.
    if input.outside_port != 443 && input.outside_port < 1024 || input.inside_port == Some(0) {
        return Err(wrong("invalid_port"));
    }
    let inside = input
        .inside_address
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            text.parse::<Ipv4Addr>()
                .ok()
                .filter(|ip| ip.is_private())
                .ok_or_else(|| wrong("invalid_address"))
        })
        .transpose()?;
    if input.enabled {
        let missing = router::missing(&pool, inside.is_some())
            .await
            .map_err(ApiError::unavailable)?;
        if !missing.is_empty() {
            return Err(ApiError::new(StatusCode::CONFLICT, "not_ready"));
        }
    }
    let mut tx = pool.begin().await?;
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    sqlx::query(
        "INSERT INTO router_port(enabled,outside_port,inside_address,inside_port,nonce)
         VALUES(false,$1,$2::inet,$3,$4)
         ON CONFLICT(only_one) DO UPDATE SET outside_port=excluded.outside_port,
             inside_address=excluded.inside_address,inside_port=excluded.inside_port",
    )
    .bind(i32::from(input.outside_port))
    .bind(inside.map(|ip| ip.to_string()))
    .bind(input.inside_port.map(i32::from))
    .bind(nonce.as_slice())
    .execute(&mut *tx)
    .await?;
    // A look at once, and no trouble from before.
    sqlx::query("UPDATE router_port SET enabled=$1,problem=NULL,tried_at=NULL")
        .bind(input.enabled)
        .execute(&mut *tx)
        .await?;
    let subject = format!(
        "{} port {}",
        if input.enabled { "open" } else { "close" },
        input.outside_port
    );
    audit(&mut tx, &actor, "router.configured", subject).await?;
    tx.commit().await?;
    router::wake();
    read(actor, State(pool)).await
}
