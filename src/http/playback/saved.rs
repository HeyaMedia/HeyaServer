//! The plan of an open playback in the database, so that a server that starts
//! goes on with the streams of the one before it.
//!
//! Memory answers every request. The row is written with the playback, read
//! when memory does not have it, and goes away with the playback itself.
use std::path::Path as FsPath;

use sqlx::{PgConnection, types::Json};

use super::*;

/// What a plan needs again. A server that cannot read it, because the form has
/// changed, passes over the row, and the client starts the title anew.
#[derive(Serialize, Deserialize)]
struct State {
    plan: Plan,
    /// The parts of the plan that no client sees.
    hints: plan::CopyHints,
    subtitle: Option<Subtitle>,
    video: Option<intent::StateData>,
    quality_fallback: bool,
    copy_only: bool,
    app: bool,
    song: Option<[Uuid; 2]>,
}

/// The plan names only a digest of the revision.
#[derive(Serialize, Deserialize)]
struct Subtitle {
    id: Uuid,
    revision: String,
}

impl State {
    fn of(plan: &Plan, video: Option<&intent::StateData>, issued: &live::Issued) -> Self {
        Self {
            hints: plan.copy.clone(),
            subtitle: plan.external_subtitle.as_ref().map(|selected| Subtitle {
                id: selected.file_id,
                revision: selected.revision.clone(),
            }),
            plan: plan.clone(),
            quality_fallback: video.is_some_and(intent::StateData::quality_fallback),
            video: video.cloned(),
            copy_only: issued.copy_only,
            app: issued.app,
            song: issued.song,
        }
    }

    fn plan(&mut self) -> Plan {
        let mut plan = self.plan.clone();
        plan.copy = std::mem::take(&mut self.hints);
        plan.external_subtitle = self.subtitle.take().map(|saved| plan::ExternalSubtitle {
            file_id: saved.id,
            revision: saved.revision,
        });
        plan
    }
}

pub(super) async fn write(
    conn: &mut PgConnection,
    id: Uuid,
    plan: &Plan,
    boundaries: &[i64],
    video: Option<&intent::StateData>,
    issued: &live::Issued,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE playbacks SET state=$2,boundaries=$3 WHERE id=$1 AND state IS NULL RETURNING id",
    )
    .bind(id)
    .bind(Json(State::of(plan, video, issued)))
    .bind(boundaries)
    .fetch_one(conn)
    .await?;
    Ok(())
}

/// Other tracks of the same stream.
pub(super) async fn revise(
    conn: &mut PgConnection,
    id: Uuid,
    plan: &Plan,
    video: &intent::StateData,
    issued: &live::Issued,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE playbacks SET state=$2 WHERE id=$1 AND state IS NOT NULL")
        .bind(id)
        .bind(Json(State::of(plan, Some(video), issued)))
        .execute(conn)
        .await?;
    Ok(())
}

/// A deleted subtitle leaves the plans that show it.
pub(super) async fn drop_subtitle(conn: &mut PgConnection, subtitle: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE playbacks SET state=jsonb_set(state,'{subtitle}','null')
         WHERE state IS NOT NULL AND state#>>'{subtitle,id}'=$1::text",
    )
    .bind(subtitle)
    .execute(conn)
    .await?;
    Ok(())
}

/// The smaller copy of a song that this playback reads.
pub(super) async fn copy(pool: &PgPool, id: Uuid, folder: &FsPath) -> sqlx::Result<()> {
    let name = folder.file_name().and_then(|name| name.to_str());
    sqlx::query("UPDATE playbacks SET song_copy=$2 WHERE id=$1 AND state IS NOT NULL")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    account_session_id: Uuid,
    expires_at: crate::Timestamp,
    state: Value,
    boundaries: Vec<i64>,
    song_copy: Option<String>,
}

/// Take this playback back into memory, or all of them.
async fn restore(pool: &PgPool, id: Option<Uuid>) -> sqlx::Result<usize> {
    // Keep a single restart on the primary key even with a generic plan.
    let rows: Vec<Row> = if let Some(id) = id {
        sqlx::query_as(
            "SELECT id,account_session_id,expires_at,state,boundaries,song_copy
             FROM playbacks WHERE id=$1 AND state IS NOT NULL AND expires_at>now()",
        )
        .bind(id)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id,account_session_id,expires_at,state,boundaries,song_copy
             FROM playbacks WHERE state IS NOT NULL AND expires_at>now()",
        )
        .fetch_all(pool)
        .await?
    };
    let mut restored = 0;
    for row in rows {
        let mut state: State = match serde_json::from_value(row.state) {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(playback = %row.id, %error, "passed over a playback of another version");
                continue;
            }
        };
        let Ok(slot) = live::reserve() else { break };
        let plan = state.plan();
        let video = state
            .video
            .map(|video| video.with_quality_fallback(state.quality_fallback));
        if let Some(name) = row.song_copy {
            encoded::attach(row.id, encoded::folder_of(&name));
        }
        let issued = live::Issued {
            session: row.account_session_id,
            copy_only: state.copy_only,
            app: state.app,
            song: state.song,
        };
        live::restore(
            row.id,
            plan,
            row.boundaries,
            video,
            issued,
            row.expires_at,
            slot,
        );
        restored += 1;
    }
    Ok(restored)
}

/// Before a request that needs the plan. Costs nothing when memory has it.
pub async fn recall(pool: &PgPool, id: Uuid) -> sqlx::Result<()> {
    if live::get(id).is_none() {
        restore(pool, Some(id)).await?;
    }
    Ok(())
}

/// Go on with the streams of the server before this one.
pub(crate) async fn recall_all(pool: &PgPool) {
    match restore(pool, None).await {
        Ok(0) => {}
        Ok(count) => tracing::info!(count, "open playbacks go on"),
        Err(error) => tracing::warn!(%error, "could not read the open playbacks"),
    }
}
