//! The certificate that an administrator gives the server.
use super::*;
use crate::http::certificate::{self, Certificate};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/network/certificate",
        get_with(read, |op| {
            admin(op, "adminCertificate")
                .summary("Show the certificate for HTTPS")
                .response::<200, Json<ServerCertificate>>()
        })
        .put_with(change, |op| {
            admin(op, "adminSetCertificate")
                .summary("Give the server a certificate for HTTPS")
                .description("Send both files as PEM text, the certificate with the ones between it and the authority. The server then speaks HTTPS at the same port, and HTTP as before. It counts from the next connection on. The key is stored encrypted and never shown.")
                .response::<200, Json<ServerCertificate>>()
        })
        .delete_with(remove, |op| {
            admin(op, "adminRemoveCertificate")
                .summary("Remove the certificate and stop HTTPS")
                .response::<200, Json<ServerCertificate>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct ServerCertificate {
    certificate: Option<Certificate>,
    /// Why the stored certificate cannot be used, such as `key_lost` when the
    /// data directory is another one.
    problem: Option<&'static str>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetCertificate {
    chain: String,
    #[schemars(with = "String")]
    key: crate::smb::Password,
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<ServerCertificate>> {
    let (certificate, problem) = match certificate::stored(&pool).await? {
        None => (None, None),
        Some(Ok(pair)) => (Some(pair.about), None),
        Some(Err(problem)) => (None, Some(problem)),
    };
    Ok(Json(ServerCertificate {
        certificate,
        problem,
    }))
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<SetCertificate>,
) -> Result<Json<ServerCertificate>> {
    let wrong = |code| ApiError::new(StatusCode::BAD_REQUEST, code);
    if input.chain.len() > 200_000 || input.key.len() > 20_000 {
        return Err(invalid());
    }
    let pair = certificate::read(&input.chain, input.key.expose()).map_err(wrong)?;
    if pair.about.until < chrono::Utc::now() {
        return Err(wrong("certificate_expired"));
    }
    let mut tx = pool.begin().await?;
    certificate::store(&mut tx, "own", &pair, input.key.expose())
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, &actor, "certificate.changed", "network").await?;
    tx.commit().await?;
    certificate::load(&pool).await?;
    read(actor, State(pool)).await
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<ServerCertificate>> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM server_certificates WHERE source='own'")
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "certificate.removed", "network").await?;
    tx.commit().await?;
    certificate::load(&pool).await?;
    read(actor, State(pool)).await
}
