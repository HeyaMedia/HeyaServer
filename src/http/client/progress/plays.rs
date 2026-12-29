//! One row per play, for statistics over time. The row that completes raises
//! the title's play count in the same transaction, so the two always agree.
use super::*;
use sqlx::PgConnection;

/// A shorter visit to a song is a skip, not a play.
pub(super) const MIN_SONG_MS: i64 = 5_000;

/// A music ticket belongs to one song and counts at most once.
pub(super) async fn song(
    tx: &mut PgConnection,
    session: &Session,
    item: Uuid,
    playback: Uuid,
    listened_ms: i64,
    position: i64,
    counted: bool,
) -> sqlx::Result<()> {
    if listened_ms < MIN_SONG_MS && !counted {
        return Ok(());
    }
    // The caller holds the ticket's row lock, so one ticket writes one row.
    sqlx::query(
        "WITH playing AS (
            UPDATE play_events SET played_ms=greatest(played_ms,$5),last_position_ms=$6,
                last_at=clock_timestamp(),completed=completed OR $7
            WHERE entity_id=$3 AND account_id=$1 AND playback_id=$4 RETURNING id)
         INSERT INTO play_events(account_id,entity_id,playback_id,started_at,played_ms,
             last_position_ms,completed,device_name)
         SELECT $1,$3,$4,clock_timestamp()-$5*interval '1 millisecond',$5,$6,$7,
             (SELECT device_name FROM account_sessions WHERE id=$2)
         WHERE NOT EXISTS (SELECT FROM playing)",
    )
    .bind(session.user)
    .bind(session.id)
    .bind(item)
    .bind(playback)
    .bind(listened_ms)
    .bind(position)
    .bind(counted)
    .execute(tx)
    .await?;
    Ok(())
}

/// Films, episodes and audiobooks report a position. A new quality, device or
/// file starts another session, so a report within 30 minutes joins the last
/// play, unless that one ended and this one started over. A pause can last as
/// long as its session. Played time never exceeds the time between reports or
/// the distance moved, so neither a seek nor a repeated report adds to it.
pub(in crate::http::client) async fn watched(
    tx: &mut PgConnection,
    session: &Session,
    item: Uuid,
    playback: Option<Uuid>,
    position: i64,
    duration: Option<i64>,
    finished: bool,
) -> sqlx::Result<()> {
    // Opening a title during its credits does not play it again.
    let enough = duration.map_or(60_000, |ms| (ms / 10).min(300_000));
    let completed: Option<bool> = sqlx::query_scalar(
        "WITH latest AS (
            SELECT id FROM play_events WHERE entity_id=$2 AND account_id=$1
            ORDER BY started_at DESC LIMIT 1
         ), playing AS (
            SELECT e.id,e.played_ms+least(greatest($4-e.last_position_ms,0),
                greatest(extract(epoch FROM clock_timestamp()-e.last_at)*1000,0))::bigint AS played
            FROM play_events e JOIN latest USING(id)
            WHERE e.playback_id=$3 OR e.last_at>clock_timestamp()-interval '30 minutes'
                AND NOT (e.completed AND $4<e.last_position_ms/2)
         )
         UPDATE play_events e SET played_ms=playing.played,last_position_ms=$4,
             last_at=greatest(e.last_at,clock_timestamp()),playback_id=coalesce($3,e.playback_id),
             completed=e.completed OR ($5 AND playing.played>=$6)
         FROM playing WHERE e.id=playing.id
         RETURNING WITH (OLD AS prior, NEW AS saved) saved.completed AND NOT prior.completed",
    )
    .bind(session.user)
    .bind(item)
    .bind(playback)
    .bind(position.max(0))
    .bind(finished)
    .bind(enough)
    .fetch_optional(&mut *tx)
    .await?;
    match completed {
        Some(true) => {
            sqlx::query(
                "UPDATE account_items SET play_count=least(play_count::bigint+1,2147483647)::int
                 WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2",
            )
            .bind(session.user)
            .bind(item)
            .execute(tx)
            .await?;
        }
        Some(false) => {}
        None => {
            sqlx::query(
                "INSERT INTO play_events(account_id,entity_id,playback_id,last_position_ms,device_name)
                 VALUES($1,$2,$3,$4,(SELECT device_name FROM account_sessions WHERE id=$5))",
            )
            .bind(session.user)
            .bind(item)
            .bind(playback)
            .bind(position.max(0))
            .bind(session.id)
            .execute(tx)
            .await?;
        }
    }
    Ok(())
}
