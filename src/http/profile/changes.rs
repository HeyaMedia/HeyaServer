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
pub struct Since {
    since: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct Feed {
    cursor: Uuid,
    server_time: DateTime<Utc>,
    sections: BTreeMap<&'static str, Page>,
}

pub async fn read(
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
    let mut tx = snapshot(pool).await?;
    // Everything that a section reads: the counters of the profile, the account
    // with its age limit, its libraries and their newest change, and the files
    // behind its audiobook chapters. While these stand, none is read.
    let cursor: Uuid = sqlx::query_scalar(concat!(
        "SELECT md5(concat_ws('/',$1::uuid,(SELECT xmin FROM accounts WHERE id=$1),
             (SELECT string_agg(concat_ws(':',l.id,l.removed_at,",
        crate::http::events::newest_changes!("l.id"),
        "),
                  ',' ORDER BY l.id)
                FROM library_access g JOIN libraries l ON l.id=g.library_id WHERE g.account_id=$1),
             (SELECT string_agg(concat_ws(':',f.id,f.status,f.probed_at),',' ORDER BY f.id)
                FROM (SELECT DISTINCT i.entity_id FROM lists l JOIN list_items i ON i.list_id=l.id
                      WHERE l.origin='saved' AND i.origin='saved' AND l.account_id=$1 AND (i.bookmark_chapter_id IS NOT NULL
                          OR i.bookmark_file_id IS NOT NULL)) held
                JOIN entity_files ef USING(entity_id) JOIN library_files f ON f.id=ef.file_id),
             (SELECT string_agg(section||':'||revision,',' ORDER BY section)
                FROM revisions WHERE scope='profile' AND account_id=$1)))::uuid"
    ))
    .bind(session.user)
    .fetch_one(&mut *tx)
    .await?;
    let mut sections = BTreeMap::new();
    if input.since == Some(cursor) {
        tx.commit().await?;
        return Ok(Feed {
            cursor,
            server_time: Utc::now(),
            sections,
        });
    }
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
        cursor,
        server_time: Utc::now(),
        sections,
    })
}
