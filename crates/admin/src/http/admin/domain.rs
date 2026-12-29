//! The own domain, for which the server gets its certificate by itself.
use super::*;
use crate::http::{
    acme::{self, Domain},
    certificate,
    cloudflare::{self, Api, Cloudflare, Trouble},
};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network/domain",
        get_with(read, |op| {
            admin(op, "adminDomain")
                .summary("Show the own domain and its certificate")
                .response::<200, Json<ServerDomain>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetDomain")
                .summary("Get a certificate from Let's Encrypt for a domain")
                .description("Let's Encrypt connects to port 443 of the name, which has to lead to this server. The order runs in the background: ask again until `ready` or `problem` is set. Send the same name again to try at once. `terms_agreed` says that the person accepts the terms of Let's Encrypt. An own certificate goes before this one.")
                .response::<200, Json<ServerDomain>>()
        })
        .delete_with(remove, |op| {
            admin(op, "adminRemoveDomain")
                .summary("Forget the domain, its records and its certificate")
                .response::<200, Json<ServerDomain>>()
        }),
    )
    .api_route(
        "/v1/admin/network/domain/cloudflare",
        put_with(connect, |op| {
            admin(op, "adminSetCloudflare")
                .summary("Let the server look after its domain at Cloudflare")
                .description("The token needs Zone Read and DNS Edit for one zone, the one that holds the domain. It is stored encrypted and never shown; leave it out to keep the stored one. The server makes an A record for the domain, follows the public address, and proves the domain for the certificate with a record, so that no port has to be open. It changes only its own records. When the name leads elsewhere already, the answer is `name_taken` with the records in `value`; `take_over` replaces them. `home_address` makes `home.<domain>` lead to that private address. `proxied` sends all requests through Cloudflare, whose terms do not allow video there.")
                .response::<200, Json<ServerDomain>>()
        })
        .delete_with(disconnect, |op| {
            admin(op, "adminRemoveCloudflare")
                .summary("Delete the server's records at Cloudflare and forget the token")
                .response::<200, Json<ServerDomain>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct ServerDomain {
    domain: Option<Domain>,
    cloudflare: Option<Cloudflare>,
    /// After a removal: names whose records are still at Cloudflare, because
    /// it did not accept the token.
    left: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetDomain {
    name: String,
    terms_agreed: bool,
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<ServerDomain>> {
    show(&pool, Vec::new()).await
}

async fn show(pool: &PgPool, left: Vec<String>) -> Result<Json<ServerDomain>> {
    Ok(Json(ServerDomain {
        domain: acme::read(pool).await?,
        cloudflare: cloudflare::read(pool).await?,
        left,
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetDomain>,
) -> Result<Json<ServerDomain>> {
    let wrong = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    let name = acme::name(&input.name).ok_or_else(|| wrong("invalid_domain"))?;
    if !input.terms_agreed {
        return Err(wrong("terms_not_agreed"));
    }
    let zone: Option<String> = sqlx::query_scalar("SELECT zone_name FROM server_cloudflare")
        .fetch_optional(&pool)
        .await?;
    if zone.is_some_and(|zone| !cloudflare::within(&name, &zone)) {
        return Err(wrong("other_zone"));
    }
    let mut tx = pool.begin().await?;
    // The account at the authority stays. `failures` stays with the same name,
    // so that trying by hand does not shorten the pauses after it.
    sqlx::query(
        "INSERT INTO server_domain AS d(name) VALUES($1)
         ON CONFLICT (only_one) DO UPDATE
         SET name=excluded.name,next_at=now(),busy_until=NULL,proof=NULL,problem=NULL,detail=NULL,
             failures=CASE WHEN d.name=excluded.name THEN d.failures ELSE 0 END,
             changed_at=clock_timestamp()",
    )
    .bind(name)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE server_cloudflare SET next_at=now(),busy_until=NULL,take_over=false")
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "domain.changed", "network").await?;
    tx.commit().await?;
    read(actor, State(pool)).await
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<ServerDomain>> {
    let mut tx = pool.begin().await?;
    let left = cloudflare::clear(&pool, &mut tx).await?;
    sqlx::query("DELETE FROM server_cloudflare")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM server_domain")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM server_certificates WHERE source='acme'")
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "domain.removed", "network").await?;
    tx.commit().await?;
    certificate::load(&pool).await?;
    show(&pool, left).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetCloudflare {
    #[schemars(with = "Option<String>")]
    token: Option<crate::smb::Password>,
    #[serde(default)]
    take_over: bool,
    home_address: Option<std::net::Ipv4Addr>,
    #[serde(default)]
    proxied: bool,
}

fn told(Trouble(code, detail): Trouble) -> ApiError {
    let status = match code {
        "token_refused" | "token_too_wide" | "zone_not_found" | "token_lost" => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::BAD_GATEWAY,
    };
    tracing::warn!(target: "heya::http::admin::domain", code, detail, "Cloudflare does not accept the settings");
    ApiError::new(status, code)
}

async fn connect(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetCloudflare>,
) -> Result<Json<ServerDomain>> {
    let wrong = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    let private =
        |ip: std::net::Ipv4Addr| crate::addresses::private_ip(ip.into()) && !ip.is_loopback();
    if input.home_address.is_some_and(|ip| !private(ip)) {
        return Err(wrong("invalid_home_address"));
    }
    let domain: Option<String> = sqlx::query_scalar("SELECT name FROM server_domain")
        .fetch_optional(&pool)
        .await?;
    let domain = domain.ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "no_domain"))?;
    let token = match input.token {
        Some(token) if token.len() <= 500 => token,
        Some(_) => return Err(wrong("token_refused")),
        None => cloudflare::token(&pool)
            .await
            .map_err(told)?
            .ok_or_else(|| wrong("token_refused"))?,
    };
    let sealed = cloudflare::seal(&token).map_err(ApiError::unavailable)?;
    let api = Api::new(token).map_err(told)?;
    let zone = api.zone().await.map_err(told)?;
    if !zone.holds(&domain) {
        return Err(wrong("other_zone"));
    }
    if !input.take_over {
        let mut names = vec![domain.clone()];
        names.extend(input.home_address.map(|_| cloudflare::home_name(&domain)));
        for name in names {
            let taken = api.taken(&pool, &zone.id, &name).await.map_err(told)?;
            if !taken.is_empty() {
                let error = ApiError::new(StatusCode::CONFLICT, "name_taken");
                return Err(error.about(format!("{name}: {}", taken.join(", "))));
            }
        }
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO server_cloudflare(zone_id,zone_name,sealed_token,home_address,proxied,take_over)
         VALUES($1,$2,$3,$4::text::inet,$5,$6)
         ON CONFLICT (only_one) DO UPDATE
         SET zone_id=excluded.zone_id,zone_name=excluded.zone_name,
             sealed_token=excluded.sealed_token,home_address=excluded.home_address,
             proxied=excluded.proxied,take_over=excluded.take_over,next_at=now(),busy_until=NULL,
             problem=NULL,detail=NULL,changed_at=clock_timestamp()",
    )
    .bind(zone.id)
    .bind(zone.name)
    .bind(sealed)
    .bind(input.home_address.map(|ip| ip.to_string()))
    .bind(input.proxied)
    .bind(input.take_over)
    .execute(&mut *tx)
    .await?;
    try_again(&mut tx).await?;
    audit(&mut tx, &actor, "cloudflare.changed", "network").await?;
    tx.commit().await?;
    show(&pool, Vec::new()).await
}

/// The certificate can be proven in another way now.
async fn try_again(conn: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE server_domain SET next_at=now(),busy_until=NULL,problem=NULL,detail=NULL,
             changed_at=clock_timestamp()",
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn disconnect(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<ServerDomain>> {
    let mut tx = pool.begin().await?;
    let left = cloudflare::clear(&pool, &mut tx).await?;
    sqlx::query("DELETE FROM server_cloudflare")
        .execute(&mut *tx)
        .await?;
    try_again(&mut tx).await?;
    audit(&mut tx, &actor, "cloudflare.removed", "network").await?;
    tx.commit().await?;
    show(&pool, left).await
}
