//! Whether somebody outside has to use HTTPS.
use super::*;
use crate::{
    http::secure::{self, Secure},
    jobs::settings,
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network/secure",
        get_with(read, |op| {
            admin(op, "adminSecureConnections")
                .summary("Read who has to use HTTPS")
                .response::<200, Json<SecureConnections>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetSecureConnections")
                .summary("Choose who has to use HTTPS")
                .description("At home HTTP always works. With `required`, everybody else gets `https_required` over HTTP. The choice counts at once. `https_missing` means that the server has neither a certificate nor a trusted proxy. `you_use_http` means that this request itself came over HTTP from outside, so that the choice would lock the caller out.")
                .response::<200, Json<SecureConnections>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct SecureConnections {
    secure: Secure,
    /// The server has a certificate or a trusted proxy.
    possible: bool,
    /// This request would still get through with `required`.
    you: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetSecureConnections {
    secure: Secure,
}

/// This request as the rule sees it.
struct Safe(bool);
impl OperationInput for Safe {}
impl<S: Sync> FromRequestParts<S> for Safe {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        Ok(Self(secure::safe(parts)))
    }
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Safe(you): Safe,
) -> Result<Json<SecureConnections>> {
    Ok(Json(SecureConnections {
        secure: secure::stored(&pool).await?,
        possible: secure::possible(),
        you,
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Safe(you): Safe,
    Json(input): Json<SetSecureConnections>,
) -> Result<Json<SecureConnections>> {
    let refused = |code| Err(ApiError::new(StatusCode::CONFLICT, code));
    if input.secure == Secure::Required {
        if !secure::possible() {
            return refused("https_missing");
        }
        if !you {
            return refused("you_use_http");
        }
    }
    let mut tx = pool.begin().await?;
    settings::store(&mut tx, secure::SETTING, Some(input.secure.name()))
        .await
        .map_err(ApiError::unavailable)?;
    let subject = format!("{}={}", secure::SETTING, input.secure.name());
    audit(&mut tx, &actor, "secure.configured", subject).await?;
    tx.commit().await?;
    secure::load(&pool).await?;
    read(actor, State(pool), Safe(you)).await
}
