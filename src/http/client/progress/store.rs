use super::*;
use sqlx::PgConnection;

pub(super) async fn target(
    tx: &mut PgConnection,
    session: &Session,
    item: Uuid,
    kinds: &[&str],
) -> Result<(), ApiError> {
    sqlx::query_scalar::<_, Uuid>(
        concat!(
            "SELECT a.id FROM accounts a JOIN account_sessions s ON s.account_id=a.id
             JOIN entities i ON i.id=$3 JOIN libraries l ON l.id=i.library_id
             JOIN library_access g ON g.library_id=l.id AND g.account_id=a.id
             WHERE a.id=$1 AND s.id=$2 AND NOT a.disabled AND i.available AND i.kind=ANY($4)
               AND s.revoked_at IS NULL AND s.expires_at>clock_timestamp() AND l.removed_at IS NULL",
            crate::rights::age_open!("i", "$1"),
            "FOR SHARE OF a,s,l,g,i"
        ),
    )
    .bind(session.user)
    .bind(session.id)
    .bind(item)
    .bind(kinds)
    .fetch_one(tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(super) struct Ticket {
    pub issued: DateTime<Utc>,
    pub now: DateTime<Utc>,
    pub delivered: bool,
    pub last_observed_at: Option<DateTime<Utc>>,
    pub counted_at: Option<DateTime<Utc>>,
    pub listened_ms: i64,
    pub part_start_ms: Option<i64>,
    pub part_duration_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub last_part: bool,
    matches_stamp: bool,
}

pub(super) async fn ticket(
    tx: &mut PgConnection,
    session: &Session,
    item: Uuid,
    playback: Uuid,
    file: Uuid,
) -> Result<Ticket, ApiError> {
    // The session names the track that holds the file, which is a copy of the
    // song when the account picked one.
    let ticket = sqlx::query_as::<_, Ticket>(concat!(
        "SELECT p.created_at AS issued,clock_timestamp() AS now,p.last_read_at IS NOT NULL AS delivered,
            p.last_observed_at,p.counted_at,p.listened_ms,p.part_start_ms,p.part_duration_ms,f.duration_ms,
            f.content_stamp=p.file_stamp AS matches_stamp,
            NOT EXISTS (SELECT FROM entity_files later JOIN library_files part ON part.id=later.file_id
                JOIN library_paths next_root ON next_root.id=part.library_path_id AND next_root.library_id=t.library_id
                WHERE later.entity_id=t.id AND later.part_number>link.part_number AND part.class='primary') AS last_part
         FROM entities i JOIN playbacks p ON p.id=$4
         JOIN entities t ON t.id=p.entity_id AND t.available
         JOIN entity_files link ON link.entity_id=t.id AND link.file_id=p.file_id
         JOIN library_files f ON f.id=link.file_id
         JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=t.library_id
         WHERE i.id=$3 AND (t.id=i.id OR i.kind='track' AND t.kind='track'
             AND EXISTS (SELECT FROM library_access g WHERE g.library_id=t.library_id AND g.account_id=$1)
             AND ",
        crate::http::client::same_recording!("i.id", "t.id"),
        ") AND p.id=$4 AND f.id=$5 AND p.account_id=$1 AND p.account_session_id=$2
           AND p.expires_at>clock_timestamp() AND f.class='primary'
           AND f.status='ok' AND f.probed_at IS NOT NULL
         FOR SHARE OF f,link FOR NO KEY UPDATE OF p"
    ))
    .bind(session.user)
    .bind(session.id)
    .bind(item)
    .bind(playback)
    .bind(file)
    .fetch_one(tx)
    .await?;
    if !ticket.matches_stamp {
        return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
    }
    Ok(ticket)
}

pub(super) struct Observation {
    pub position: Option<i64>,
    pub finished: bool,
    pub preferred_file: Option<Uuid>,
    pub observed_at: Option<DateTime<Utc>>,
    pub record_played_at: bool,
}

/// The file to remember as the chosen edition. A part with one file offers no
/// choice, so playing it keeps an edition that was chosen for another part.
async fn edition(
    tx: &mut PgConnection,
    account: Uuid,
    item: Uuid,
    file: Uuid,
) -> sqlx::Result<Option<Uuid>> {
    let keep: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM account_items p
             JOIN entity_files chosen ON chosen.entity_id=p.entity_id AND chosen.file_id=p.preferred_file_id
             JOIN entity_files played ON played.entity_id=p.entity_id AND played.file_id=$3
             WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=$2 AND chosen.part_number<>played.part_number
               AND NOT EXISTS (SELECT FROM entity_files other JOIN library_files f ON f.id=other.file_id
                   WHERE other.entity_id=p.entity_id AND other.part_number=played.part_number
                     AND other.file_id<>played.file_id AND f.class='primary' AND f.status='ok'))",
    )
    .bind(account)
    .bind(item)
    .bind(file)
    .fetch_one(tx)
    .await?;
    Ok((!keep).then_some(file))
}

pub(super) async fn persist(
    tx: &mut PgConnection,
    account: Uuid,
    item: Uuid,
    observation: Observation,
) -> sqlx::Result<bool> {
    let preferred = match observation.preferred_file {
        Some(file) => edition(tx, account, item, file).await?,
        None => None,
    };
    let invalidate_undo: Option<bool> = sqlx::query_scalar(
        "WITH stamp AS (SELECT least(coalesce($6,clock_timestamp()),clock_timestamp()) AS observed)
         INSERT INTO account_items AS p(account_id,entity_id,position,position_unit,finished,
             position_unknown,preferred_file_id,last_observed_at,updated_at,last_played_at,shelf_changed_at)
         SELECT $1,$2,coalesce($3::bigint,0),'ms',$4,$3 IS NULL,$5,
             stamp.observed,stamp.observed,CASE WHEN $7 THEN stamp.observed END,clock_timestamp() FROM stamp
         ON CONFLICT(account_id,entity_id) DO UPDATE SET
             position=coalesce($3,p.position,0),position_unit='ms',finished=excluded.finished,
             position_unknown=coalesce(p.position_unknown,true) AND excluded.position_unknown,
             preferred_file_id=coalesce(excluded.preferred_file_id,p.preferred_file_id),
             last_observed_at=excluded.last_observed_at,
             updated_at=CASE WHEN (p.position,p.finished) IS DISTINCT FROM (coalesce($3,p.position),excluded.finished)
                 THEN excluded.updated_at ELSE p.updated_at END,
             last_played_at=CASE WHEN $7 AND (p.position,p.finished) IS DISTINCT FROM (coalesce($3,p.position),excluded.finished)
                 THEN excluded.last_played_at ELSE p.last_played_at END,
             continue_hidden=p.continue_hidden AND (p.position,p.finished) IS NOT DISTINCT FROM
                 (coalesce($3,p.position),excluded.finished),
             shelf_changed_at=CASE WHEN (p.position,p.finished,p.preferred_file_id,p.position_unknown)
                 IS DISTINCT FROM (coalesce($3,p.position),excluded.finished,
                     coalesce(excluded.preferred_file_id,p.preferred_file_id),p.position_unknown AND excluded.position_unknown)
                 THEN excluded.shelf_changed_at ELSE p.shelf_changed_at END
         WHERE p.position_unit IS NULL OR greatest(p.updated_at,p.last_observed_at)<excluded.last_observed_at
         RETURNING WITH (OLD AS prior, NEW AS saved) prior.undo_token IS NOT NULL
             AND (prior.position,prior.finished,prior.preferred_file_id,prior.position_unknown)
                     IS DISTINCT FROM (saved.position,saved.finished,saved.preferred_file_id,saved.position_unknown)",
    )
    .bind(account)
    .bind(item)
    .bind(observation.position)
    .bind(observation.finished)
    .bind(preferred)
    .bind(observation.observed_at)
    .bind(observation.record_played_at)
    .fetch_optional(&mut *tx)
    .await?;
    // No row returns when a newer state is already saved.
    let applied = invalidate_undo.is_some();
    if invalidate_undo == Some(true) {
        sqlx::query(
            "UPDATE account_items SET undo_token=NULL,undo_expires_at=NULL,
                previous_position=NULL,previous_position_unit=NULL,previous_finished=NULL,previous_play_count=NULL,
                previous_last_played_at=NULL,previous_preferred_file_id=NULL,previous_continue_hidden=NULL,
                previous_reading_file_id=NULL,previous_reading_spine_item=NULL,previous_reading_page=NULL,
                previous_reading_progression=NULL,previous_audiobook_chapter_id=NULL,previous_position_unknown=NULL
             WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2",
        )
        .bind(account)
        .bind(item)
        .execute(tx)
        .await?;
    }
    Ok(applied)
}
