//! What plays now. A ticket says only what a player may read, and it lives for
//! hours. A playback runs while its player says so.

use sqlx::Postgres;

use super::*;

/// Whether the playback `p` of the sign-in `s` runs, or is paused with its player
/// still there. Every place that shows or counts playbacks asks this.
///
/// Players report at least every 15 seconds. An app of a compatible API that
/// reports nothing still reads, and one that pauses may say nothing until it goes
/// on. A sign-in plays one thing at a time, which is the last one heard.
macro_rules! runs {
    () => {
        "(greatest(p.heard_at,CASE WHEN s.app IS NOT NULL THEN p.last_read_at END)
              >clock_timestamp()-CASE WHEN p.paused AND s.app IS NOT NULL
                  THEN interval '5 minutes' ELSE interval '30 seconds' END
          AND NOT EXISTS (SELECT FROM playback_sessions later
              WHERE later.account_session_id=p.account_session_id AND later.id<>p.id
                AND later.heard_at>p.heard_at AND later.expires_at>clock_timestamp()))"
    };
}
pub(crate) use runs;

/// How many sign-ins play now. A paused player counts only when asked for.
pub(crate) async fn playing(pool: &PgPool, paused: bool) -> sqlx::Result<i64> {
    sqlx::query_scalar(concat!(
        "SELECT count(DISTINCT p.account_session_id) FROM playback_sessions p
         JOIN account_sessions s ON s.id=p.account_session_id
         WHERE p.expires_at>clock_timestamp() AND s.revoked_at IS NULL AND ($1 OR NOT p.paused) AND ",
        runs!()
    ))
    .bind(paused)
    .fetch_one(pool)
    .await
}

/// Which playbacks run or are paused.
pub(super) async fn running(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(concat!(
        "SELECT p.id FROM playback_sessions p JOIN account_sessions s ON s.id=p.account_session_id
         WHERE p.expires_at>clock_timestamp() AND ",
        runs!()
    ))
    .fetch_all(pool)
    .await
}

async fn note(pool: &PgPool, query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>) {
    let saved = async {
        let mut tx = crate::db::begin_unsynced(pool).await?;
        query.execute(&mut *tx).await?;
        tx.commit().await
    };
    // The next sign comes within seconds.
    if let Err(error) = saved.await {
        tracing::debug!(%error, "could not note what a player plays");
    }
}

/// The player of this sign-in has the title open. Of several playbacks of it the
/// one that was heard goes on, then the newest: a song that repeats is loaded
/// again while it plays.
pub(in crate::http) async fn heard(pool: &PgPool, session: Uuid, title: Uuid, paused: bool) {
    let query = sqlx::query(concat!(
        "UPDATE playback_sessions SET heard_at=clock_timestamp(),paused=$3,
             paused_at=CASE WHEN $3 THEN coalesce(paused_at,clock_timestamp()) END WHERE id=(
             SELECT p.id FROM playback_sessions p
             WHERE p.account_session_id=$1 AND p.expires_at>clock_timestamp()
               AND (p.entity_id=$2 OR p.entity_id IS NULL AND EXISTS (SELECT FROM entity_files l
                        WHERE l.file_id=p.file_id AND l.entity_id=$2) OR ",
        crate::http::client::same_recording!("p.entity_id", "$2"),
        ")
             ORDER BY coalesce(p.heard_at>clock_timestamp()-interval '1 minute',false) DESC,p.id DESC
             LIMIT 1)"
    ))
    .bind(session)
    .bind(title)
    .bind(paused);
    note(pool, query).await;
}

/// The player is still there, with what it had open.
pub(in crate::http) async fn still_there(pool: &PgPool, session: Uuid) {
    let query = sqlx::query(
        "UPDATE playback_sessions SET heard_at=clock_timestamp() WHERE id=(
             SELECT id FROM playback_sessions WHERE account_session_id=$1 AND heard_at IS NOT NULL
               AND expires_at>clock_timestamp() ORDER BY heard_at DESC LIMIT 1)",
    )
    .bind(session);
    note(pool, query).await;
}

/// The player of this sign-in stopped the title, or whatever it had open.
pub(in crate::http) async fn silent(pool: &PgPool, session: Uuid, title: Option<Uuid>) {
    let query = sqlx::query(
        "UPDATE playback_sessions p SET heard_at=NULL,paused=false,paused_at=NULL
         WHERE account_session_id=$1 AND heard_at IS NOT NULL
           AND ($2::uuid IS NULL OR entity_id=$2 OR entity_id IS NULL AND EXISTS (
               SELECT FROM entity_files l WHERE l.file_id=p.file_id AND l.entity_id=$2))",
    )
    .bind(session)
    .bind(title);
    note(pool, query).await;
}

/// When every socket has told its client that a playback ended.
const TOLD_BY: std::time::Duration = std::time::Duration::from_secs(8);

/// End the videos that have been paused for longer than an administrator allows.
pub(in crate::http) async fn end_long_pauses(pool: &PgPool) -> anyhow::Result<()> {
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.id FROM playback_sessions p CROSS JOIN stream_limits l
         WHERE p.paused AND p.paused_at<=clock_timestamp()-l.pause_minutes*interval '1 minute'
           AND p.expires_at>clock_timestamp()
           AND EXISTS (SELECT FROM entities e WHERE e.kind IN ('movie','episode')
               AND (e.id=p.entity_id OR p.entity_id IS NULL AND e.id IN (
                   SELECT entity_id FROM entity_files WHERE file_id=p.file_id)))",
    )
    .fetch_all(pool)
    .await?;
    for id in due {
        let mut tx = pool.begin().await?;
        // Look before the row goes.
        let player = player_on_title(&mut tx, id).await?;
        // It can have gone on meanwhile.
        let ended = sqlx::query(
            "DELETE FROM playback_sessions p USING stream_limits l WHERE p.id=$1 AND p.paused
               AND p.paused_at<=clock_timestamp()-l.pause_minutes*interval '1 minute'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        if !ended {
            continue;
        }
        live::ended(id, live::Ended::PausedTooLong);
        clear(id);
        let Some((account, session)) = player else {
            continue;
        };
        let title = players::open_item(account, session);
        // Its socket tells within a few seconds why the video ended. A player
        // that is stopped before that can no longer say so. One that still has
        // the title open after it does not know the reason.
        tokio::spawn(async move {
            tokio::time::sleep(TOLD_BY).await;
            if players::open_item(account, session) == title
                && players::paused(account, session) == Some(true)
            {
                let stop = players::Instruction::Control(players::Command::Stop {});
                players::send_to(account, session, stop);
            }
        });
    }
    Ok(())
}
