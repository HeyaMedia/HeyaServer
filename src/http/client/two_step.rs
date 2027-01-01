use aide::{
    axum::{
        ApiRouter,
        routing::{get_with, post_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    extract::State,
    http::{StatusCode, header},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};

use super::{ApiError, Attempt, Peer, Session, SignedIn, password_slot, protected, unauthorized};
use crate::{account, http::admin::errors};
use account::two_step::{self, Factor, Status};

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/account/two-step",
            get_with(status, |op| {
                errors::<403>(protected(op), &["sign_in_required", "read_only"])
                    .id("twoStepStatus")
                    .tag("Sessions")
                    .summary("Read two-step sign-in status")
                    .response::<200, Json<Status>>()
            })
            .post_with(start, |op| {
                errors::<409>(manage(op, &["wrong_password"]), &["two_step_on"])
                    .id("startTwoStep")
                    .summary("Start two-step sign-in setup")
                    .response::<200, Json<Setup>>()
            }),
        )
        .api_route(
            "/v1/account/two-step/confirm",
            post_with(confirm, |op| {
                let op = errors::<409>(manage(op, &[]), &["setup_ended"]);
                errors::<422>(op, &["two_step_code_wrong"])
                    .id("confirmTwoStep")
                    .summary("Enable two-step sign-in and make recovery codes")
                    .response::<200, Json<RecoveryCodes>>()
            }),
        )
        .api_route(
            "/v1/account/two-step/recovery-codes",
            post_with(renew, |op| {
                manage(op, &["wrong_password", "two_step_code_wrong"])
                    .id("renewTwoStepRecoveryCodes")
                    .summary("Replace the two-step recovery codes")
                    .response::<200, Json<RecoveryCodes>>()
            }),
        )
        .api_route(
            "/v1/account/two-step/off",
            post_with(off, |op| {
                manage(op, &["wrong_password", "two_step_code_wrong"])
                    .id("disableTwoStep")
                    .summary("Turn off two-step sign-in")
                    .response::<204, ()>()
            }),
        )
}

fn manage<'a>(op: TransformOperation<'a>, codes: &[&str]) -> TransformOperation<'a> {
    let mut forbidden = vec!["sign_in_required", "read_only"];
    forbidden.extend_from_slice(codes);
    let op = errors::<403>(protected(op), &forbidden);
    let op = errors::<429>(op, &["busy", "too_many_attempts"]);
    errors::<503>(op, &["service_unavailable"]).tag("Sessions")
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StartTwoStep {
    password: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConfirmTwoStep {
    #[serde(deserialize_with = "code_text")]
    code: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ChangeTwoStep {
    password: String,
    #[serde(deserialize_with = "code_text")]
    code: String,
}

fn code_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(super::optional_code(deserializer)?.unwrap_or_default())
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TwoStepSetup")]
struct Setup {
    secret: String,
    uri: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TwoStepRecoveryCodes")]
struct RecoveryCodes {
    recovery_codes: Vec<String>,
}

async fn status(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Status>, ApiError> {
    if session.read_only {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "read_only"));
    }
    Ok(Json(two_step::status(&pool, session.user).await?))
}

async fn start(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<StartTwoStep>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<Setup>), ApiError> {
    let attempt = Attempt::new(&peer, &session.username, None);
    let mut tx = current_password(&pool, &session, &attempt, input.password).await?;
    let secret = two_step::start(&mut tx, session.user)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "two_step_on"))?;
    let username = sqlx::query_scalar::<_, String>("SELECT username FROM accounts WHERE id=$1")
        .bind(session.user)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    let name = utf8_percent_encode(&username, NON_ALPHANUMERIC);
    let uri = format!("otpauth://totp/Heya:{name}?secret={secret}&issuer=Heya");
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(Setup { secret, uri }),
    ))
}

async fn confirm(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<ConfirmTwoStep>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<RecoveryCodes>), ApiError> {
    let attempt = Attempt::new(&peer, &session.username, None);
    check_wait(&attempt, &session.username)?;
    let tx = locked_account(&pool, &session, None).await?;
    let mut tx = checked_code(tx, &session, attempt, &input.code, true).await?;
    two_step::enable(&mut tx, session.user).await?;
    make_recovery_codes(tx, session.user).await
}

async fn renew(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<ChangeTwoStep>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<RecoveryCodes>), ApiError> {
    let attempt = Attempt::new(&peer, &session.username, None);
    let tx = current_password(&pool, &session, &attempt, input.password).await?;
    let tx = checked_code(tx, &session, attempt, &input.code, false).await?;
    make_recovery_codes(tx, session.user).await
}

async fn make_recovery_codes(
    mut tx: Transaction<'_, Postgres>,
    account: uuid::Uuid,
) -> Result<([(header::HeaderName, &'static str); 1], Json<RecoveryCodes>), ApiError> {
    let recovery_codes = two_step::make_recovery_codes(&mut tx, account)
        .await
        .map_err(ApiError::unavailable)?;
    tx.commit().await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(RecoveryCodes { recovery_codes }),
    ))
}

async fn off(
    SignedIn(session): SignedIn,
    peer: Peer,
    State(pool): State<PgPool>,
    Json(input): Json<ChangeTwoStep>,
) -> Result<StatusCode, ApiError> {
    let attempt = Attempt::new(&peer, &session.username, None);
    let tx = current_password(&pool, &session, &attempt, input.password).await?;
    let mut tx = checked_code(tx, &session, attempt, &input.code, false).await?;
    two_step::remove(&mut tx, session.user).await?;
    crate::db::audit(
        &mut tx,
        Some(session.user),
        "account.two_step_off",
        session.user,
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn check_wait(attempt: &Attempt, username: &str) -> Result<(), ApiError> {
    if attempt.wait().is_some() {
        attempt.refused(true, true);
        attempt.note(Some(username.to_owned()), true);
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
        ));
    }
    Ok(())
}

pub(super) async fn current_password(
    pool: &PgPool,
    session: &Session,
    attempt: &Attempt,
    password: String,
) -> Result<Transaction<'static, Postgres>, ApiError> {
    check_wait(attempt, &session.username)?;
    let _slot = password_slot()?;
    check_wait(attempt, &session.username)?;
    let password_hash = account::checked_password(pool, session.user, password)
        .await
        .map_err(ApiError::unavailable)?;
    let Some(password_hash) = password_hash else {
        attempt.refused(false, true);
        attempt.note(Some(session.username.clone()), false);
        let mut conn = pool.acquire().await?;
        crate::db::audit(
            &mut conn,
            Some(session.user),
            "account.password_refused",
            session.user,
        )
        .await?;
        return Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_password"));
    };
    locked_account(pool, session, Some(&password_hash)).await
}

async fn locked_account(
    pool: &PgPool,
    session: &Session,
    password_hash: Option<&str>,
) -> Result<Transaction<'static, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    let locked: Option<bool> = sqlx::query_scalar(
        "SELECT $2::text IS NULL OR password_hash=$2 FROM accounts
         WHERE id=$1 AND NOT disabled FOR NO KEY UPDATE",
    )
    .bind(session.user)
    .bind(password_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_sessions WHERE id=$1 AND account_id=$2
         AND NOT api_token AND NOT read_only AND revoked_at IS NULL AND expires_at>clock_timestamp())",
    )
    .bind(session.id)
    .bind(session.user)
    .fetch_one(&mut *tx)
    .await?;
    match locked {
        Some(true) if live => Ok(tx),
        Some(false) if live => Err(ApiError::new(StatusCode::FORBIDDEN, "wrong_password")),
        _ => Err(unauthorized()),
    }
}

async fn checked_code(
    mut tx: Transaction<'static, Postgres>,
    session: &Session,
    attempt: Attempt,
    code: &str,
    pending: bool,
) -> Result<Transaction<'static, Postgres>, ApiError> {
    let wrong = || {
        let status = if pending {
            StatusCode::UNPROCESSABLE_ENTITY
        } else {
            StatusCode::FORBIDDEN
        };
        ApiError::new(status, "two_step_code_wrong")
    };
    let Some(factor) = Factor::load(&mut tx, session.user, pending).await? else {
        if pending {
            return Err(ApiError::new(StatusCode::CONFLICT, "setup_ended"));
        }
        return Err(wrong());
    };
    check_wait(&attempt, &session.username)?;
    match factor
        .check(&mut tx, session.user, code, !pending)
        .await
        .map_err(ApiError::unavailable)?
    {
        two_step::Code::Accepted => Ok(tx),
        two_step::Code::Wrong => {
            attempt.refused(false, true);
            attempt.note(Some(session.username.clone()), false);
            tx.commit().await?;
            Err(wrong())
        }
        two_step::Code::Limited => {
            attempt.refused(true, true);
            attempt.note(Some(session.username.clone()), true);
            Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
            ))
        }
    }
}
