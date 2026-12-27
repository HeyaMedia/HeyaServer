//! Personal API tokens. A token is an `account_sessions` row that the user made,
//! so it authenticates like a sign-in. Every handler here takes [`SignedIn`]:
//! a token cannot list, create or revoke tokens.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{ApiError, Identity, invalid};
use crate::{account, http::client::SignedIn};

const MAX_TOKENS: i64 = 50;

/// The stored expiry of a token without an end date. `expires_at` is read as an
/// ordinary timestamp, so `infinity` cannot stand here.
macro_rules! no_expiry {
    () => {
        "timestamptz '9999-12-31 00:00:00+00'"
    };
}

/// The columns of [`ApiToken`]. A token is unused while both times are equal.
macro_rules! columns {
    () => {
        concat!(
            "id, device_name AS name, created_at,
             nullif(last_seen_at, created_at) AS last_used_at,
             nullif(expires_at, ",
            no_expiry!(),
            ") AS expires_at,
             read_only, used_by AS app"
        )
    };
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct ApiToken {
    id: Uuid,
    name: String,
    created_at: crate::Timestamp,
    /// Null until the first use. Later uses are recorded at most once a minute.
    last_used_at: Option<crate::Timestamp>,
    /// Null when the token does not expire.
    expires_at: Option<crate::Timestamp>,
    /// The token reads, and every change is refused with `403` and `read_only`.
    read_only: bool,
    /// What the last app that used MCP with this token calls itself.
    app: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NewApiToken {
    /// 1 to 80 characters after surrounding spaces are removed.
    name: String,
    /// Days until the token expires, 1 to 3650. Omit it for no expiry.
    days: Option<i32>,
    /// The token may read and change nothing. Without it the token may do what
    /// the account may.
    #[serde(default)]
    read_only: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CreatedApiToken {
    #[serde(flatten)]
    details: ApiToken,
    /// The bearer token. No later request returns it.
    token: String,
}

pub(super) async fn list(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<ApiToken>>, ApiError> {
    Ok(Json(
        sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM account_sessions
              WHERE account_id=$1 AND api_token AND revoked_at IS NULL AND expires_at>now()
              ORDER BY created_at DESC, id DESC",
        ))
        .bind(session.user)
        .fetch_all(&pool)
        .await?,
    ))
}

pub(super) async fn create(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<NewApiToken>,
) -> Result<(StatusCode, Json<CreatedApiToken>), ApiError> {
    let name = input.name.trim();
    if name.is_empty()
        || name.chars().count() > 80
        || name.chars().any(char::is_control)
        || input.days.is_some_and(|days| !(1..=3650).contains(&days))
    {
        return Err(invalid());
    }
    let token = account::token();
    let mut tx = pool.begin().await?;
    // The lock makes the limit exact and orders this after a password reset or
    // a disabled account, which revoke the sign-in that asks.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(session.user)
        .fetch_one(&mut *tx)
        .await?;
    let (signed_in, live): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM account_sessions s JOIN accounts a ON a.id=s.account_id
                       WHERE s.id=$2 AND s.revoked_at IS NULL AND NOT a.disabled),
                (SELECT count(*) FROM account_sessions
                 WHERE account_id=$1 AND api_token AND revoked_at IS NULL AND expires_at>now())",
    )
    .bind(session.user)
    .bind(session.id)
    .fetch_one(&mut *tx)
    .await?;
    if !signed_in {
        return Err(crate::http::client::unauthorized());
    }
    if live >= MAX_TOKENS {
        return Err(ApiError::new(StatusCode::CONFLICT, "token_limit"));
    }
    let details = sqlx::query_as(concat!(
        "INSERT INTO account_sessions(token_hash,account_id,device_name,api_token,read_only,expires_at)
         VALUES($1,$2,$3,true,$5,coalesce(now()+make_interval(days=>$4),",
        no_expiry!(),
        ")) RETURNING ",
        columns!(),
    ))
    .bind(account::digest(&token))
    .bind(session.user)
    .bind(name)
    .bind(input.days)
    .bind(input.read_only)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedApiToken { details, token }),
    ))
}

pub(super) async fn revoke(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode, ApiError> {
    let target = account::Revoke::Token {
        id,
        user: session.user,
    };
    if account::revoke(&pool, target).await? == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(StatusCode::NO_CONTENT)
}
