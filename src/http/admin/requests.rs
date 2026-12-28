//! The HeyArr that takes the requests of the accounts.
use super::*;
use crate::{
    http::{
        ai,
        requests::{Desk, Fault},
    },
    smb::Password,
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/requests",
        get_with(read, |op| {
            admin(op, "adminRequests")
                .summary("Read whether HeyArr takes requests for this server")
                .description("This asks HeyArr each time.")
                .response::<200, Json<Shown>>()
        })
        .put_with(set, |op| {
            let op = admin(op, "adminSetRequests")
                .summary("Connect HeyArr, which takes requests for titles that the libraries lack")
                .description("The key is one for programs, made in HeyArr under Settings, Account. It is saved only when HeyArr takes it.")
                .response::<200, Json<Shown>>();
            let op = errors::<400>(op, &["invalid_input"]);
            errors::<409>(
                op,
                &["heyarr_key_refused", "heyarr_address_refused", "heyarr_too_old"],
            )
            .response::<503, Json<Problem>>()
        })
        .delete_with(remove, |op| {
            admin(op, "adminRemoveRequests")
                .summary("Disconnect HeyArr. Its requests stay there.")
                .response::<204, ()>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "RequestsConnection")]
struct Shown {
    /// `ready`, `not_connected`, `unreachable`, `key_refused` or
    /// `address_refused`: then the name of this address is missing in
    /// `HEYARR_HOSTS`. The key itself is never returned.
    state: &'static str,
    address: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RequestsConnect")]
struct Connect {
    /// HTTPS, or HTTP to a machine of the home network.
    address: String,
    #[schemars(with = "String")]
    key: Password,
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<Shown>> {
    Ok(Json(match Desk::read(&pool).await? {
        None => Shown {
            state: "not_connected",
            address: None,
        },
        Some(desk) => Shown {
            state: desk
                .test()
                .await
                .map_or_else(|fault| fault.state(), |()| "ready"),
            address: Some(desk.address),
        },
    }))
}

async fn set(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(new): Json<Connect>,
) -> Result<Json<Shown>> {
    let address = ai::address(&new.address).ok_or_else(invalid)?;
    if !ai::sound(&new.key) {
        return Err(invalid());
    }
    let desk = Desk::new(address, new.key);
    let refused = |code| ApiError::new(StatusCode::CONFLICT, code);
    desk.test().await.map_err(|fault| match fault {
        Fault::KeyRefused => refused("heyarr_key_refused"),
        Fault::AddressRefused => refused("heyarr_address_refused"),
        Fault::NotFound => refused("heyarr_too_old"),
        fault => fault.into(),
    })?;
    let mut tx = pool.begin().await?;
    desk.save(&mut tx).await.map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "requests.connected", "heyarr").await?;
    tx.commit().await?;
    Ok(Json(Shown {
        state: "ready",
        address: Some(desk.address),
    }))
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    Desk::forget(&mut tx).await?;
    audit(&mut tx, &actor, "requests.disconnected", "heyarr").await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
