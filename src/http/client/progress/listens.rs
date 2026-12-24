//! Plays of songs that a client reports later, such as ones made while the
//! server did not answer. The client names each play, so sending it twice
//! changes nothing.
use super::{music::threshold, plays::MIN_SONG_MS, *};
use chrono::TimeDelta;
use sqlx::PgConnection;

const MAX: usize = 100;
/// How far a client's clock may be ahead.
const AHEAD: TimeDelta = TimeDelta::minutes(5);
const OLDEST: TimeDelta = TimeDelta::days(30);

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http::client) struct Listen {
    /// The play's ID, a UUIDv7 that the client made.
    id: Uuid,
    /// The song.
    item_id: Uuid,
    /// The file that was played.
    file_id: Uuid,
    started_at: DateTime<Utc>,
    /// When the values below were true.
    observed_at: DateTime<Utc>,
    position_ms: i64,
    /// Time really played, without pauses and seeks.
    listened_ms: i64,
    #[serde(default)]
    finished: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http::client) struct Listens {
    /// At most 100 plays.
    listens: Vec<Listen>,
}

#[derive(Serialize, JsonSchema)]
pub(in crate::http::client) struct ListenResult {
    id: Uuid,
    /// The server has the play. Forget it.
    accepted: bool,
    /// Why it was refused: `invalid`, `in_future`, `too_old`, `not_found` or
    /// `conflict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
pub(in crate::http::client) struct ListenResults {
    results: Vec<ListenResult>,
}

enum Refused {
    Code(&'static str),
    Failed(ApiError),
}

impl From<sqlx::Error> for Refused {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error.into())
    }
}

pub(in crate::http::client) async fn save(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Listens>,
) -> Result<Json<ListenResults>, ApiError> {
    if input.listens.len() > MAX {
        return Err(invalid());
    }
    let mut results = Vec::with_capacity(input.listens.len());
    for listen in input.listens {
        let code = match report(&pool, &session, &listen).await {
            Ok(()) => None,
            Err(Refused::Code(code)) => Some(code),
            Err(Refused::Failed(error)) => return Err(error),
        };
        results.push(ListenResult {
            id: listen.id,
            accepted: code.is_none(),
            code,
        });
    }
    Ok(Json(ListenResults { results }))
}

/// A whole play of a song that a player of another API reports. The same ID
/// counts once. The text says why it was refused.
pub(in crate::http::client) async fn played(
    pool: &PgPool,
    session: &Session,
    id: Uuid,
    (item_id, file_id): (Uuid, Uuid),
    started_at: DateTime<Utc>,
    length_ms: i64,
) -> Result<Result<(), &'static str>, ApiError> {
    let listen = Listen {
        id,
        item_id,
        file_id,
        started_at,
        observed_at: started_at + TimeDelta::milliseconds(length_ms),
        position_ms: length_ms,
        listened_ms: length_ms,
        finished: true,
    };
    match report(pool, session, &listen).await {
        Ok(()) => Ok(Ok(())),
        Err(Refused::Code(code)) => Ok(Err(code)),
        Err(Refused::Failed(error)) => Err(error),
    }
}

/// The length of the file, when it holds this song and the account can open it.
async fn length(
    tx: &mut PgConnection,
    account: Uuid,
    item: Uuid,
    file: Uuid,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar::<_, Option<i64>>(concat!(
        "SELECT f.duration_ms FROM entities i
         JOIN entity_files link ON link.file_id=$3
         JOIN entities t ON t.id=link.entity_id AND t.kind='track' AND t.available
         JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
         JOIN library_files f ON f.id=link.file_id AND f.class='primary'
         WHERE i.id=$2 AND (t.id=i.id OR ",
        crate::http::client::same_recording!("i.id", "t.id"),
        ") LIMIT 1"
    ))
    .bind(account)
    .bind(item)
    .bind(file)
    .fetch_optional(tx)
    .await
    .map(|found| found.map(Option::unwrap_or_default))
}

async fn report(pool: &PgPool, session: &Session, listen: &Listen) -> Result<(), Refused> {
    let Listen {
        id,
        item_id: item,
        started_at: started,
        observed_at: observed,
        position_ms: position,
        ..
    } = *listen;
    if id.get_version_num() != 7 || position < 0 || listen.listened_ms < 0 || observed < started {
        return Err(Refused::Code("invalid"));
    }
    let now = Utc::now();
    if observed > now + AHEAD {
        return Err(Refused::Code("in_future"));
    }
    if started < now - OLDEST {
        return Err(Refused::Code("too_old"));
    }
    let mut tx = pool.begin().await?;
    match store::target(&mut tx, session, item, &["track"]).await {
        Ok(()) => {}
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            return Err(Refused::Code("not_found"));
        }
        Err(error) => return Err(Refused::Failed(error)),
    }
    let duration = length(&mut tx, session.user, item, listen.file_id)
        .await?
        .ok_or(Refused::Code("not_found"))?;
    let mut listened = listen
        .listened_ms
        .min((observed - started).num_milliseconds());
    let mut position = position;
    if duration > 0 {
        listened = listened.min(duration);
        position = position.min(duration);
    }

    // A play below the shortest one counts as a skip and keeps no row.
    let mut count = false;
    let mut kept: Option<(Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT account_id,entity_id,completed FROM play_events WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if kept.is_none() && (listened >= MIN_SONG_MS || listened >= threshold(duration)) {
        count = listened >= threshold(duration);
        let added = sqlx::query(
            "INSERT INTO play_events(id,account_id,entity_id,started_at,last_at,last_position_ms,
                 played_ms,completed,device_name)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,(SELECT device_name FROM account_sessions WHERE id=$9))
             ON CONFLICT(id) DO NOTHING",
        )
        .bind(id)
        .bind(session.user)
        .bind(item)
        .bind(started)
        .bind(observed)
        .bind(position)
        .bind(listened)
        .bind(count)
        .bind(session.id)
        .execute(&mut *tx)
        .await?;
        if added.rows_affected() == 0 {
            // Another request added it first.
            count = false;
            kept = sqlx::query_as(
                "SELECT account_id,entity_id,completed FROM play_events WHERE id=$1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        }
    }
    if let Some((account, song, completed)) = kept {
        // An ID of another account tells nothing about it.
        if account != session.user {
            return Err(Refused::Code("not_found"));
        }
        if song != item {
            return Err(Refused::Code("conflict"));
        }
        count = !completed && listened >= threshold(duration);
        sqlx::query(
            "UPDATE play_events SET played_ms=greatest(played_ms,$2),
                 last_position_ms=CASE WHEN $3>=last_at THEN $4 ELSE last_position_ms END,
                 last_at=greatest(last_at,$3),completed=completed OR $5
             WHERE id=$1",
        )
        .bind(id)
        .bind(listened)
        .bind(observed)
        .bind(position)
        .bind(count)
        .execute(&mut *tx)
        .await?;
    }

    let at = observed.min(now);
    store::persist(
        &mut tx,
        session.user,
        item,
        store::Observation {
            position: Some(position),
            finished: listen.finished,
            preferred_file: None,
            observed_at: Some(at),
            record_played_at: false,
        },
    )
    .await?;
    if count {
        sqlx::query(
            "UPDATE entity_progress SET play_count=least(play_count::bigint+1,2147483647)::int,
                last_played_at=greatest(last_played_at,$3::timestamptz),shelf_changed_at=clock_timestamp()
             WHERE account_id=$1 AND entity_id=$2",
        )
        .bind(session.user)
        .bind(item)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        crate::scrobble::enqueue(pool, &mut tx, session.user)
            .await
            .map_err(|error| Refused::Failed(ApiError::unavailable(error)))?;
    }
    tx.commit().await?;
    Ok(())
}
