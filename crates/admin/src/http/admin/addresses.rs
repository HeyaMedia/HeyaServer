//! The addresses of this server that an administrator adds.
use super::{network::revision, *};
use crate::http::{
    reach::{self, Reach},
    server::{self, Address},
};

const MOST: usize = 32;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/network/reach",
            post_with(try_port, |op| {
                admin(op, "adminTryPort")
                    .summary("Try from outside whether a port leads to this server")
                    .description("heya.media tells the public IPv4 address and calls the port there, for up to 8 seconds. It learns the address and the port and stores neither. `open` null means that it cannot tell: it asked from the same home and got no answer, or the port is 443, where most servers speak TLS only. With `domain` it also looks the own domain up and asks over HTTPS, where the certificate has to be valid.")
                    .response::<200, Json<Reach>>()
            }),
        )
        .api_route(
        "/v1/admin/network/addresses",
        get_with(read, |op| {
            admin(op, "adminServerAddresses")
                .summary("Show the addresses of this server")
                .response::<200, Json<ServerAddresses>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetServerAddresses")
                .summary("Set the addresses that the server cannot find itself")
                .description("Send the list whole. An address has a scheme, a host and a port, and no path. With `invalid_address`, `value` holds the entry that is wrong. `changed_meanwhile` means that `revision` is not the latest one.")
                .response::<200, Json<ServerAddresses>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct ServerAddresses {
    /// The addresses that the server finds itself. Empty in a container.
    found: Vec<Address>,
    /// The server runs in a container and cannot see an address that others
    /// reach. Somebody has to add one.
    container: bool,
    own: Vec<Address>,
    /// Send it back with a change.
    revision: u64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetServerAddresses {
    /// At most 32.
    own: Vec<Address>,
    revision: u64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TryPort {
    /// The public port at the router: 80, 443, or from 1024.
    port: u16,
    /// Try the own domain too: whether it leads here, and its certificate.
    #[serde(default)]
    domain: bool,
}

async fn try_port(
    _: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<TryPort>,
) -> Result<Json<Reach>> {
    let mut domain = None;
    if input.domain {
        domain = sqlx::query_scalar("SELECT name FROM server_domain")
            .fetch_optional(&pool)
            .await?;
        if domain.is_none() {
            return Err(ApiError::new(StatusCode::CONFLICT, "no_domain"));
        }
    }
    reach::check(input.port, domain).await.map(Json)
}

fn number(own: &[Address]) -> u64 {
    let rows = own.iter().map(|a| (a.place.name().into(), a.url.clone()));
    revision(&rows.collect::<Vec<_>>())
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<ServerAddresses>> {
    let own = server::own(&mut *pool.acquire().await?).await?;
    Ok(Json(ServerAddresses {
        found: server::found(),
        container: server::contained(),
        revision: number(&own),
        own,
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetServerAddresses>,
) -> Result<Json<ServerAddresses>> {
    if input.own.len() > MOST {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "too_many"));
    }
    let (mut urls, mut places) = (Vec::new(), Vec::new());
    for address in input.own {
        let Some(url) = server::plain(&address.url).filter(|url| !urls.contains(url)) else {
            let entry = address.url.chars().take(300).collect();
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_address").about(entry));
        };
        urls.push(url);
        places.push(address.place.name());
    }
    let mut tx = pool.begin().await?;
    // Two administrators must not write over each other.
    sqlx::query("LOCK TABLE server_addresses IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    if number(&server::own(&mut tx).await?) != input.revision {
        return Err(conflict("changed_meanwhile"));
    }
    sqlx::query("DELETE FROM server_addresses WHERE url<>ALL($1)")
        .bind(&urls)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO server_addresses(url,place) SELECT * FROM unnest($1::text[],$2::text[])
         ON CONFLICT (url) DO UPDATE SET place=excluded.place",
    )
    .bind(&urls)
    .bind(&places)
    .execute(&mut *tx)
    .await?;
    audit(&mut tx, &actor, "network.addresses", "network").await?;
    tx.commit().await?;
    read(actor, State(pool)).await
}
