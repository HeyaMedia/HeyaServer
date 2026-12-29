//! The key with which this server looks songs up at AcoustID.
use super::*;
use crate::metadata::acoustid::{self, Connection};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/metadata/acoustid",
        get_with(read, |op| {
            admin(op, "adminAcoustId")
                .summary("Read whether this server is connected to AcoustID")
                .description("While the state is waiting, ask again every few seconds: this looks at AcoustID for the approval.")
                .response::<200, Json<Shown>>()
        })
        .post_with(connect, |op| {
            let op = admin(op, "adminConnectAcoustId")
                .summary("Ask AcoustID for a link by which a person approves this server")
                .description("Songs are looked up with the key of that person. Heya submits nothing in their name. A link that is still open is given again.")
                .response::<200, Json<Shown>>();
            errors::<503>(op, &["acoustid_unavailable"])
        })
        .delete_with(remove, |op| {
            admin(op, "adminDisconnectAcoustId")
                .summary("Remove the key for AcoustID, or stop waiting for the approval")
                .response::<200, Json<Shown>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AcoustIdConnection")]
struct Shown {
    /// Refused means that AcoustID does not take the key any more. Connect again.
    #[schemars(extend("enum" = ["none","waiting","connected","refused"]))]
    state: String,
    /// The page of AcoustID where a person approves. Only while waiting.
    link: Option<String>,
    /// What that page asks for when it is opened without the link.
    code: Option<String>,
    expires_at: Option<crate::Timestamp>,
    connected_at: Option<crate::Timestamp>,
}

impl From<Connection> for Shown {
    fn from(now: Connection) -> Self {
        Shown {
            state: if now.state.is_empty() {
                "none".into()
            } else {
                now.state
            },
            link: now.link,
            code: now.code,
            expires_at: now.expires_at,
            connected_at: now.connected_at,
        }
    }
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<Shown>> {
    let now = acoustid::settle(&pool).await;
    Ok(Json(now.map_err(ApiError::unavailable)?.into()))
}

async fn connect(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<Shown>> {
    let now = acoustid::connect(&pool).await.map_err(|error| {
        tracing::warn!(target: "heya::http::admin::acoustid", %error, "could not get a link from AcoustID");
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "acoustid_unavailable")
    })?;
    let mut db = pool.acquire().await?;
    audit(&mut db, &actor, "metadata.acoustid_requested", "acoustid").await?;
    Ok(Json(now.into()))
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<Shown>> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM acoustid_connection")
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "metadata.acoustid_removed", "acoustid").await?;
    tx.commit().await?;
    Ok(Json(Connection::default().into()))
}
