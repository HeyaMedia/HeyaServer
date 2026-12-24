use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Page, Session, current_revision, entry::Section, invalid, limit, page, snapshot,
    timed_problem,
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Since {
    since: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Feed {
    cursor: Uuid,
    server_time: DateTime<Utc>,
    sections: BTreeMap<&'static str, Page>,
}

pub(super) async fn read(
    session: Result<Session, ApiError>,
    State(pool): State<PgPool>,
    input: Result<Query<Since>, QueryRejection>,
) -> Response {
    let response = match (session, input) {
        (Ok(session), Ok(Query(input))) => read_feed(&pool, session, input).await,
        (Err(error), _) => Err(error),
        (_, Err(_)) => Err(invalid()),
    };
    match response {
        Ok(feed) => Json(feed).into_response(),
        Err(error) => timed_problem(error).into_response(),
    }
}

async fn read_feed(pool: &PgPool, session: Session, input: Since) -> Result<Feed, ApiError> {
    // Older clients still send a cursor. Each response is a fresh, grant-filtered snapshot.
    let _ = input.since;
    let mut tx = snapshot(pool).await?;
    let mut sections = BTreeMap::new();
    // The account has one revision, and the snapshot holds it still.
    let revision = current_revision(&mut tx, session.user, Section::Queue).await?;
    for section in Section::ALL {
        let state = page(
            &mut tx,
            session.user,
            section,
            revision,
            None,
            limit(None)?,
            true,
        )
        .await?;
        sections.insert(section.name(), state);
    }
    tx.commit().await?;
    Ok(Feed {
        cursor: Uuid::now_v7(),
        server_time: Utc::now(),
        sections,
    })
}
