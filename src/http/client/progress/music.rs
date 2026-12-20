//! A deck reports audible time independently of its seek position. One
//! authorized ticket can increment the account's play count at most once.
use super::*;

#[derive(sqlx::FromRow)]
struct Deck {
    duration: i64,
    delivered: bool,
    matches_stamp: bool,
    issued: DateTime<Utc>,
    now: DateTime<Utc>,
    previous: Option<DateTime<Utc>>,
    heard: i64,
    counted: bool,
}

fn threshold(duration: i64) -> i64 {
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
    let mut count = false;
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
        let deck = sqlx::query_as::<_, Deck>(
            "SELECT (p.plan->>'duration_ms')::bigint AS duration,p.delivered_bytes>0 AS delivered,
                f.stamp=t.stamp AS matches_stamp,p.created_at AS issued,clock_timestamp() AS now,
                (p.plan#>>'{_audio,observed_at}')::timestamptz AS previous,
                coalesce((p.plan#>>'{_audio,listened_ms}')::bigint,0) AS heard,
                coalesce((p.plan#>>'{_audio,counted}')::boolean,false) AS counted
             FROM account a JOIN login_session l ON l.account_id=a.id
             JOIN library_access g ON g.account_id=a.id JOIN media_item i ON i.library_id=g.library_id
             JOIN media_source s ON s.item_id=i.id
             JOIN library_file f ON f.id=s.file_id AND f.library_id=i.library_id
             JOIN file_ticket t ON t.file_id=f.id AND t.session_digest=l.digest
             JOIN playback p ON p.ticket=t.digest
             WHERE p.id=$1 AND a.id=$2 AND l.digest=$3 AND i.id=$4 AND f.id=$5
               AND a.enabled AND i.available AND i.kind='track' AND f.class='primary'
               AND NOT f.retired AND f.missing_since IS NULL AND NOT (f.probe ? 'error')
               AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
               AND l.expires_at>clock_timestamp() AND t.expires_at>clock_timestamp()
               AND p.plan#>>'{_audio,item_id}'=i.id::text
             FOR SHARE OF a,l,g,i,s,f,t FOR NO KEY UPDATE OF p",
        ).bind(playback).bind(session.user).bind(&session.digest).bind(item).bind(file)
            .fetch_one(&mut *tx).await?;
        if !deck.matches_stamp {
            return Err(ApiError::new(StatusCode::CONFLICT, "rescan_required"));
        }
        if deck.previous.is_some_and(|last| observed <= last) || heard < deck.heard {
            return Ok(());
        }
        // The timestamp used for cross-device ordering cannot place a device
        // in the future. Preserve the client timestamp only for ticket retries.
        at = Some(observed.min(deck.now));
        if deck.duration > 0 {
            position = position.min(deck.duration);
        }
        let elapsed = (deck.now - deck.issued).num_milliseconds().max(0);
        let listened = heard.min(elapsed);
        count = !deck.counted && deck.delivered && listened >= threshold(deck.duration);
        sqlx::query(
            "UPDATE playback SET plan=jsonb_set(plan,'{_audio}',(plan->'_audio') ||
             jsonb_build_object('listened_ms',$2::bigint,'counted',$3::boolean,'observed_at',$4::timestamptz))
             WHERE id=$1",
        ).bind(playback).bind(listened).bind(deck.counted || count).bind(observed).execute(&mut *tx).await?;
    } else if input.file_id.is_some() || input.listened_ms.is_some() {
        return Err(invalid());
    }

    // Same-position saves protect against a delayed write without resurfacing
    // a hidden title or moving an unchanged track to the top of history.
    sqlx::query(
        "WITH stamp AS (SELECT least(coalesce($5,clock_timestamp()),clock_timestamp()) AS observed)
         INSERT INTO media_progress AS p(account_id,item_id,position,unit,finished,updated_at,reading_state)
         SELECT $1,i.id,$3,'ms',$4,stamp.observed,jsonb_build_object('music',jsonb_build_object('observed_at',stamp.observed))
         FROM media_item i JOIN library_access g USING(library_id) CROSS JOIN stamp
         WHERE i.id=$2 AND i.kind='track' AND i.available AND g.account_id=$1
         ON CONFLICT(account_id,item_id) DO UPDATE SET
          position=excluded.position,unit='ms',finished=excluded.finished,
          updated_at=CASE WHEN (p.position,p.finished) IS DISTINCT FROM (excluded.position,excluded.finished)
             THEN excluded.updated_at ELSE p.updated_at END,
          continue_hidden=p.continue_hidden AND (p.position,p.finished) IS NOT DISTINCT FROM (excluded.position,excluded.finished),
          shelf_changed_at=CASE WHEN (p.position,p.finished) IS DISTINCT FROM (excluded.position,excluded.finished)
             THEN clock_timestamp() ELSE p.shelf_changed_at END,
          reading_state=jsonb_set(p.reading_state,'{music}',coalesce(p.reading_state->'music','{}') || (excluded.reading_state->'music'))
         WHERE greatest(p.updated_at,(p.reading_state#>>'{music,observed_at}')::timestamptz)<excluded.updated_at",
    ).bind(session.user).bind(item).bind(position).bind(input.finished).bind(at)
        .execute(&mut *tx).await?;
    if count {
        // Another device may already own the newer resume position. Count
        // this independent listen without replacing that position.
        sqlx::query(
            "UPDATE media_progress SET shelf_changed_at=clock_timestamp(),reading_state=jsonb_set(reading_state,'{music}',
             coalesce(reading_state->'music','{}') || jsonb_build_object(
               'play_count',coalesce((reading_state#>>'{music,play_count}')::bigint,0)+1,
               'last_played_at',greatest((reading_state#>>'{music,last_played_at}')::timestamptz,$3::timestamptz)))
             WHERE account_id=$1 AND item_id=$2",
        ).bind(session.user).bind(item).bind(at).execute(&mut *tx).await?;
    }
    tx.commit().await?;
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
