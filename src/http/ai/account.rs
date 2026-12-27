//! The switch of each account, and whether AI can be asked for it now.
use aide::axum::{ApiRouter, routing::get_with};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{Settings, Task, Trouble};
use crate::http::{
    ApiError,
    client::{Session, protected},
};

pub(in crate::http) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/account/ai",
        get_with(read, |op| {
            protected(op)
                .id("accountAi")
                .tag("Account")
                .summary("Read whether this account can use AI")
                .response::<200, Json<View>>()
        })
        .put_with(set, |op| {
            protected(op)
                .id("setAccountAi")
                .tag("Account")
                .summary("Turn AI on or off for this account")
                .response::<200, Json<View>>()
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AccountAiChange")]
struct Change {
    on: bool,
    may_use_history: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AccountAi")]
struct View {
    /// The account's own switch. Off sends nothing for it.
    on: bool,
    /// What the account played and watched may be sent to the provider.
    may_use_history: bool,
    /// `ready`, or why not: `not_allowed` (an administrator has to allow it),
    /// `off_for_account`, `off`, `no_key`, `limit_reached`, `key_refused`,
    /// `no_credit` or `waiting`.
    state: &'static str,
}

/// What an account chose.
#[derive(Clone, Copy, sqlx::FromRow)]
pub(in crate::http) struct Chosen {
    on: bool,
    pub(in crate::http) history: bool,
}

impl Chosen {
    pub(in crate::http) async fn read(pool: &PgPool, session: &Session) -> sqlx::Result<Self> {
        sqlx::query_as(
            "SELECT NOT ai_off AS \"on\",ai_history AS history FROM accounts WHERE id=$1",
        )
        .bind(session.user)
        .fetch_one(pool)
        .await
    }

    /// Why nothing can be asked for this account now, or nothing.
    pub(in crate::http) async fn trouble(
        self,
        pool: &PgPool,
        session: &Session,
        settings: &Settings,
        task: Task,
    ) -> sqlx::Result<Option<Trouble>> {
        if !session.rights.permissions.may_use_ai {
            return Ok(Some(Trouble::NotAllowed));
        }
        if !self.on {
            return Ok(Some(Trouble::OffForAccount));
        }
        settings.trouble(pool, task).await
    }
}

async fn read(session: Session, State(pool): State<PgPool>) -> Result<Json<View>, ApiError> {
    let chosen = Chosen::read(&pool, &session).await?;
    let settings = Settings::read(&pool).await?;
    let trouble = chosen
        .trouble(&pool, &session, &settings, Task::Assistant)
        .await?;
    Ok(Json(View {
        on: chosen.on,
        may_use_history: chosen.history,
        state: trouble.map_or("ready", Trouble::code),
    }))
}

async fn set(
    session: Session,
    State(pool): State<PgPool>,
    Json(data): Json<Change>,
) -> Result<Json<View>, ApiError> {
    sqlx::query("UPDATE accounts SET ai_off=NOT $2,ai_history=$3 WHERE id=$1")
        .bind(session.user)
        .bind(data.on)
        .bind(data.may_use_history)
        .execute(&pool)
        .await?;
    read(session, State(pool)).await
}
