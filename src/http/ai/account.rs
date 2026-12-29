//! The switch of each account, and whether AI can be asked for it now.
use aide::axum::{ApiRouter, routing::get_with};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{Settings, Task, Trouble, refused};
use crate::http::{
    ApiError,
    client::{Session, SignedIn, protected, signed_in},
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
            signed_in(op)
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
    /// What the server can be asked for while the state is `ready`:
    /// `assistant`, `titles`, `tonight` and `recap`. An administrator can turn
    /// off each one.
    tasks: Vec<&'static str>,
    /// Whether this account can ask about its playing video. Local answers need no provider.
    watch: bool,
}

/// The codes of [`may_ask`] and of the question after it, by their status.
pub(super) const REFUSED: &[&str] = &["not_allowed", "off_for_account"];
pub(super) const TROUBLES: &[&str] = &[
    "off",
    "no_key",
    "limit_reached",
    "key_refused",
    "no_credit",
    "model_unknown",
    "waiting",
    "unreachable",
    "too_long",
    "declined",
    "failed",
];

/// The settings to ask with, when the account may ask for this now.
pub(super) async fn may_ask(
    pool: &PgPool,
    session: &Session,
    task: Task,
) -> Result<(Settings, Chosen), ApiError> {
    let chosen = Chosen::read(pool, session).await?;
    let settings = Settings::read(pool).await?;
    match chosen.trouble(pool, session, &settings, task).await? {
        Some(trouble) => Err(refused(trouble)),
        None => Ok((settings, chosen)),
    }
}

/// Local answers need the feature switches, but no provider or budget.
pub(super) async fn may_watch(pool: &PgPool, session: &Session) -> Result<Settings, ApiError> {
    let chosen = Chosen::read(pool, session).await?;
    let settings = Settings::read(pool).await?;
    if let Some(trouble) = chosen.closed(session) {
        return Err(refused(trouble));
    }
    if !settings.on || !settings.has(Task::Assistant) {
        return Err(refused(Trouble::Off));
    }
    Ok(settings)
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
        match self.closed(session) {
            Some(trouble) => Ok(Some(trouble)),
            None => settings.trouble(pool, task).await,
        }
    }

    fn closed(self, session: &Session) -> Option<Trouble> {
        if !session.rights.permissions.may_use_ai {
            return Some(Trouble::NotAllowed);
        }
        (!self.on).then_some(Trouble::OffForAccount)
    }
}

async fn read(session: Session, State(pool): State<PgPool>) -> Result<Json<View>, ApiError> {
    let chosen = Chosen::read(&pool, &session).await?;
    let settings = Settings::read(&pool).await?;
    let trouble = match chosen.closed(&session) {
        Some(trouble) => Some(trouble),
        None => settings.state(&pool, Task::Assistant).await?,
    };
    Ok(Json(View {
        watch: chosen.closed(&session).is_none() && settings.on && settings.has(Task::Assistant),
        tasks: Task::ALL
            .into_iter()
            // Only administrators have the one, and the other is a part of the host.
            .filter(|task| !matches!(task, Task::Tidy | Task::HostWords) && settings.has(*task))
            .filter(|task| *task != Task::Host || settings.has(Task::HostWords))
            .map(Task::name)
            .collect(),
        on: chosen.on,
        may_use_history: chosen.history,
        state: trouble.map_or("ready", Trouble::code),
    }))
}

// Not for a personal token: an app must not let itself have more.
async fn set(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(data): Json<Change>,
) -> Result<Json<View>, ApiError> {
    sqlx::query("UPDATE accounts SET ai_off=NOT $2,ai_history=$3 WHERE id=$1")
        .bind(session.user)
        .bind(data.on)
        .bind(data.may_use_history)
        .execute(&pool)
        .await?;
    if !data.on || !data.may_use_history {
        super::host::forget(session.user);
    }
    read(session, State(pool)).await
}
