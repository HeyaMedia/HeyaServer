//! The Chromecasts of the house: who may use them, and one typed by hand.
use std::net::{IpAddr, SocketAddr};

use super::*;
use crate::http::{cast, players};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/devices",
            get_with(list, |op| {
                admin(op, "adminDevices")
                    .summary("List the Chromecasts that apps reported or somebody typed")
                    .response::<200, Json<Vec<CastDevice>>>()
            })
            .post_with(add, |op| {
                let op = admin(op, "adminAddDevice")
                    .summary("Add a Chromecast by its address")
                    .description("The server connects to it and asks for its name, for at most five seconds. Apps at home then show the device without finding it themselves.")
                    .response::<201, Json<CastDevice>>();
                let op = errors::<400>(op, &["not_a_private_address", "invalid_input"]);
                errors::<409>(op, &["device_unreachable"])
            }),
        )
        .api_route(
            "/v1/admin/devices/{id}",
            put_with(change, |op| {
                let op = admin(op, "adminChangeDevice")
                    .summary("Choose which accounts may use a device")
                    .description("Administrators always may. What another account plays there stops.")
                    .response::<204, ()>();
                errors::<400>(op, &["invalid_input"])
            })
            .delete_with(remove, |op| {
                admin(op, "adminRemoveDevice")
                    .summary("Forget a device")
                    .description("What plays there stops. A device that an app still sees comes back, open to everyone.")
                    .response::<204, ()>()
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct CastDevice {
    id: Uuid,
    name: String,
    model: String,
    address: String,
    port: i32,
    /// Whether it has a screen.
    video: bool,
    /// Somebody typed its address.
    by_hand: bool,
    /// Every account may use it. Otherwise only `accounts` and administrators.
    everyone: bool,
    accounts: Vec<Uuid>,
    /// When an app last reported it, to the hour.
    seen_at: crate::Timestamp,
}

async fn devices(pool: &PgPool, id: Option<Uuid>) -> Result<Vec<CastDevice>> {
    let all = sqlx::query_as(
        "SELECT d.id,d.name,d.model,host(d.address) AS address,d.port,d.shows_video AS video,
                d.by_hand,d.everyone,d.seen_at,
                ARRAY(SELECT a.account_id FROM cast_device_accounts a
                      WHERE a.device_id=d.id ORDER BY 1) AS accounts
         FROM cast_devices d WHERE $1::uuid IS NULL OR d.id=$1 ORDER BY d.name,d.id",
    );
    Ok(all.bind(id).fetch_all(pool).await?)
}

async fn list(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<CastDevice>>> {
    Ok(Json(devices(&pool, None).await?))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddDevice {
    /// An IP address of the home network.
    address: IpAddr,
    /// 8009 without one.
    port: Option<u16>,
}

async fn add(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<AddDevice>,
) -> Result<(StatusCode, Json<CastDevice>)> {
    let refused = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    if !cast::at_home(input.address) {
        return Err(refused("not_a_private_address"));
    }
    let port = input.port.unwrap_or(8009);
    if port == 0 {
        return Err(refused("invalid_input"));
    }
    let at = SocketAddr::new(input.address.to_canonical(), port);
    let about = cast::look(at)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "device_unreachable"))?;
    let mut tx = pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO cast_devices(device_key,name,model,address,port,shows_video,by_hand)
         VALUES($1,$2,$3,$4::inet,$5,$6,true)
         ON CONFLICT (device_key) DO UPDATE SET name=excluded.name,model=excluded.model,
             address=excluded.address,port=excluded.port,shows_video=excluded.shows_video,
             by_hand=true,seen_at=now()
         RETURNING id",
    )
    .bind(about.key)
    .bind(about.name)
    .bind(about.model)
    .bind(at.ip().to_string())
    .bind(i32::from(port))
    .bind(about.video)
    .fetch_one(&mut *tx)
    .await?;
    audit(&mut tx, &actor, "device.added", id).await?;
    tx.commit().await?;
    let device = devices(&pool, Some(id)).await?.pop().ok_or_else(hidden)?;
    Ok((StatusCode::CREATED, Json(device)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeviceAccess {
    everyone: bool,
    /// Who may use it when `everyone` is false.
    #[serde(default)]
    accounts: Vec<Uuid>,
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<DeviceAccess>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let key: String =
        sqlx::query_scalar("UPDATE cast_devices SET everyone=$2 WHERE id=$1 RETURNING device_key")
            .bind(id)
            .bind(input.everyone)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(hidden)?;
    sqlx::query("DELETE FROM cast_device_accounts WHERE device_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let known = sqlx::query(
        "INSERT INTO cast_device_accounts(device_id,account_id)
         SELECT $1,id FROM accounts WHERE id IN (SELECT unnest($2::uuid[]))",
    )
    .bind(id)
    .bind(&input.accounts)
    .execute(&mut *tx)
    .await?;
    let asked: std::collections::HashSet<_> = input.accounts.iter().collect();
    if known.rows_affected() != asked.len() as u64 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let may: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM accounts WHERE $2 OR is_admin
             OR id IN (SELECT account_id FROM cast_device_accounts WHERE device_id=$1)",
    )
    .bind(id)
    .bind(input.everyone)
    .fetch_all(&mut *tx)
    .await?;
    audit(&mut tx, &actor, "device.access", id).await?;
    tx.commit().await?;
    players::keep_device_for(&key, &may);
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let key: String =
        sqlx::query_scalar("DELETE FROM cast_devices WHERE id=$1 RETURNING device_key")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(hidden)?;
    audit(&mut tx, &actor, "device.removed", id).await?;
    tx.commit().await?;
    players::keep_device_for(&key, &[]);
    Ok(StatusCode::NO_CONTENT)
}
