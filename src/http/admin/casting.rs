//! The address that a Chromecast fetches from.
use super::{engine::save, *};
use crate::http::{cast, server};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network/casting",
        get_with(read, |op| {
            admin(op, "adminCasting")
                .summary("Read which address Chromecasts fetch from")
                .response::<200, Json<Casting>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetCasting")
                .summary("Choose which address Chromecasts fetch from")
                .description("An address has a scheme, a host and a port, and no path. A Chromecast asks a public DNS server, so a name that only the home network knows does not work: use the IP address. Null lets the server find one. `invalid_address` means that it is no such address.")
                .response::<204, ()>()
                .response::<400, Json<Problem>>()
        }),
    )
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Casting {
    /// Null: the address that the app uses when it is an IP address at home,
    /// or else one of the server at home.
    address: Option<String>,
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<Casting>> {
    let address = cast::chosen_address(&pool).await?;
    Ok(Json(Casting { address }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<Casting>,
) -> Result<StatusCode> {
    let address = match input.address {
        Some(text) => Some(
            server::plain(&text)
                .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_address"))?,
        ),
        None => None,
    };
    let values = [(cast::ADDRESS, address)];
    save(&pool, &actor, "casting.configured", &values).await?;
    Ok(StatusCode::NO_CONTENT)
}
