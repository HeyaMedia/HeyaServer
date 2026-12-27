//! The own domain, for which the server gets its certificate by itself.
use super::*;
use crate::http::{
    acme::{self, Domain},
    certificate,
};

pub(super) fn routes() -> ApiRouter<PgPool> {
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
                .summary("Forget the domain and its certificate")
                .response::<200, Json<ServerDomain>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct ServerDomain {
    domain: Option<Domain>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetDomain {
    name: String,
    terms_agreed: bool,
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<ServerDomain>> {
    let domain = acme::read(&pool).await?;
    Ok(Json(ServerDomain { domain }))
}

async fn change(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(input): Json<SetDomain>,
) -> Result<Json<ServerDomain>> {
    let wrong = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    let name = acme::name(&input.name).ok_or_else(|| wrong("invalid_domain"))?;
    if !input.terms_agreed {
        return Err(wrong("terms_not_agreed"));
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
    audit(&mut tx, &actor, "domain.changed", "network").await?;
    tx.commit().await?;
    read(actor, State(pool)).await
}

async fn remove(actor: Admin, State(pool): State<PgPool>) -> Result<Json<ServerDomain>> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM server_domain")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM server_certificates WHERE source='acme'")
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "domain.removed", "network").await?;
    tx.commit().await?;
    certificate::load(&pool).await?;
    read(actor, State(pool)).await
}
