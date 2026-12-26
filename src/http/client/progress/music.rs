//! A deck reports audible time independently of its seek position. One
//! authorized ticket can increment the account's play count at most once.
use super::*;

pub(super) fn threshold(duration: i64) -> i64 {
    if duration > 0 {
        (duration / 2 + duration % 2).min(240_000)
    } else {
        240_000
    }
}

pub(super) async fn save(
    pool: &PgPool,
    session: &Session,
    item: Uuid,
    input: &Progress,
) -> Result<(), ApiError> {
    let mut tx = pool.begin().await?;
    store::target(&mut tx, session, item, &["track"]).await?;
    let mut count = false;
    let mut reported = None;
    let mut started = false;
    let mut at = input.observed_at;
    let mut position = input.position;
    if let Some(playback) = input.playback_id {
        let (Some(file), Some(observed), Some(heard)) = (input.file_id, at, input.listened_ms)
        else {
            return Err(invalid());
        };
        if heard < 0 {
            return Err(invalid());
        }
        let deck = store::ticket(&mut tx, session, item, playback, file).await?;
        if deck.last_observed_at.is_some_and(|last| observed <= last) || heard < deck.listened_ms {
            return Ok(());
        }
        started = deck.last_observed_at.is_none();
        // Keep the cursor ordered across devices without letting client clocks
        // place it in the future. Ticket retries use the original timestamp.
        at = Some(observed.min(deck.now));
        let duration = deck.duration_ms.unwrap_or_default();
        if duration > 0 {
            position = position.min(duration);
        }
        let elapsed = (deck.now - deck.issued).num_milliseconds().max(0);
        let listened = heard.min(elapsed);
        reported = Some((playback, listened));
        count = deck.counted_at.is_none() && deck.delivered && listened >= threshold(duration);
        sqlx::query(
            "UPDATE playback_sessions SET listened_ms=$2,last_observed_at=$3,
                counted_at=CASE WHEN $4 THEN clock_timestamp() ELSE counted_at END WHERE id=$1",
        )
        .bind(playback)
        .bind(listened)
        .bind(observed)
        .bind(count)
        .execute(&mut *tx)
        .await?;
    } else if input.file_id.is_some() || input.listened_ms.is_some() {
        return Err(invalid());
    }

    store::persist(
        &mut tx,
        session.user,
        item,
        store::Observation {
            // A song has no place to go on from. The play below keeps where
            // this one play was.
            position: Some(0),
            finished: input.finished,
            preferred_file: None,
            observed_at: at,
            record_played_at: false,
        },
    )
    .await?;
    if let Some((playback, listened)) = reported {
        plays::song(&mut tx, session, item, playback, listened, position, count).await?;
        if count {
            crate::scrobble::enqueue(pool, &mut tx, session.user)
                .await
                .map_err(ApiError::unavailable)?;
        }
    }
    if count {
        // A separate listen can qualify after another device saved a newer cursor.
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
    } else if !input.finished {
        // The next report of this song brings all of it again.
        crate::db::unsynced(&mut tx).await?;
    }
    tx.commit().await?;
    if let Some(playback) = input.playback_id {
        crate::http::playback::started(playback);
    }
    if started {
        crate::scrobble::lastfm::now_playing(pool.clone(), session.user, item);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qualification_is_half_or_four_minutes() {
        assert_eq!(threshold(120001), 60001);
        assert_eq!(threshold(600000), 240000);
        assert_eq!(threshold(0), 240000);
    }
}
