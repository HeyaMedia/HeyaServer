//! Songs that a client is about to play, so that what they lack is measured
//! first. A play asks for its own song by the way.
use super::*;
use crate::{http::events, sonic::now};

const MAX: usize = 20;
/// The most songs of one account that wait for their levels. More are dropped.
const WAITING: usize = 60;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Song {
    /// The song.
    id: Uuid,
    /// The file that the player uses, when it knows it.
    file_id: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AnalyzeSongs {
    /// At most 20 songs, in the order in which they play.
    items: Vec<Song>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct AnalyzedSong {
    id: Uuid,
    file_id: Uuid,
    /// As in the answer of `POST /v1/play/audio`, with what is known now.
    loudness: loudness::Loudness,
    audible: Audible,
    /// Loudness or the audible part is still to come. The event
    /// `song_measured` says when.
    pending: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct AnalyzedSongs {
    songs: Vec<AnalyzedSong>,
}

struct Found {
    answer: AnalyzedSong,
    stamp: String,
    /// The measured times fit this file's only mix.
    one_mix: bool,
    tagged: bool,
}

pub(super) async fn analyze_songs(
    session: Session,
    State(pool): State<PgPool>,
    Json(req): Json<AnalyzeSongs>,
) -> Result<Json<AnalyzedSongs>> {
    if req.items.len() > MAX {
        return Err(bad("too_many_items"));
    }
    let mut found = Vec::with_capacity(req.items.len());
    for song in &req.items {
        // A song that the account may not play is left out, as if it were gone.
        if let Ok(song) = read(&pool, &session, song).await {
            found.push(song);
        }
    }
    let waiting = events::asked(session.user);
    let still = now::still_waiting(&pool, &waiting).await?;
    let done: Vec<_> = waiting
        .iter()
        .filter(|file| !still.contains(file))
        .copied()
        .collect();
    events::forget(session.user, &done);
    let mut room = WAITING.saturating_sub(still.len());
    let wanted: Vec<_> = found
        .iter()
        .filter(|song| {
            let file = song.answer.file_id;
            if still.contains(&file) {
                return true;
            }
            let free = room > 0;
            room = room.saturating_sub(1);
            free
        })
        .map(|song| now::Wanted {
            file_id: song.answer.file_id,
            stamp: song.stamp.clone(),
            playing: false,
            tagged: song.tagged,
        })
        .collect();
    // Registered before the jobs exist, so that no event is missed.
    for song in &found {
        if wanted.iter().any(|w| w.file_id == song.answer.file_id) {
            events::ask(session.user, song.answer.file_id, song.answer.id);
        }
    }
    let queued = now::want(&pool, &wanted)
        .await
        .map_err(ApiError::unavailable)?;
    let idle: Vec<_> = wanted
        .iter()
        .map(|w| w.file_id)
        .filter(|file| !queued.contains(file) && !still.contains(file))
        .collect();
    events::forget(session.user, &idle);
    let songs = found
        .into_iter()
        .map(|mut song| {
            let answer = &mut song.answer;
            answer.pending = queued.contains(&answer.file_id)
                && (!answer.loudness.known() || song.one_mix && !answer.audible.known());
            song.answer
        })
        .collect();
    Ok(Json(AnalyzedSongs { songs }))
}

async fn read(pool: &PgPool, session: &Session, song: &Song) -> Result<Found> {
    let (item, _) = audio_item(pool, session.user, song.id, None, false).await?;
    if !item.is_track() {
        return Err(bad("not_a_track"));
    }
    let own: Vec<Uuid> = sqlx::query_scalar(
        "SELECT f.id FROM entity_files link JOIN entities i ON i.id=link.entity_id
         JOIN library_files f ON f.id=link.file_id
         WHERE i.id=$1 AND i.available AND f.class='primary' AND f.status='ok'
         ORDER BY link.part_number,f.id",
    )
    .bind(song.id)
    .fetch_all(pool)
    .await?;
    let picked = picked_file(pool, session.user, song.id).await?;
    let file_id = match song.file_id {
        Some(asked) => {
            let copy = async || -> sqlx::Result<bool> {
                let copies = copy_files(pool, session.user, song.id).await?;
                Ok(copies.iter().any(|copy| copy.file_id == asked))
            };
            let allowed = own.contains(&asked)
                || picked.as_ref().is_some_and(|p| p.file_id == asked)
                || copy().await?;
            allowed.then_some(asked)
        }
        None => match picked {
            Some(picked) => Some(picked.file_id),
            None => preferred_file(pool, session.user, song.id, item.parent())
                .await?
                .or(own.first().copied()),
        },
    }
    .ok_or_else(hidden)?;
    // The grant of the file's library and the account's limits apply here too.
    let source = source(pool, session, file_id).await?;
    let streams = source.probe["streams"].as_array();
    let mut audio = streams
        .into_iter()
        .flatten()
        .filter(|stream| stream["codec_type"] == "audio");
    let stream = audio.next().ok_or_else(hidden)?;
    let one_mix = audio.next().is_none();
    let (mut loudness, _) = loudness::describe(&source.probe, stream, false);
    let tagged = loudness.known();
    let stamp = source.file.stamp.clone();
    loudness
        .stored(pool, file_id, &stamp, &source.probe)
        .await?;
    let length: Option<i64> =
        sqlx::query_scalar("SELECT duration_ms FROM library_files WHERE id=$1")
            .bind(file_id)
            .fetch_one(pool)
            .await?;
    let audible = if one_mix {
        audible(pool, file_id, &stamp, length.unwrap_or_default()).await?
    } else {
        Audible::default()
    };
    Ok(Found {
        answer: AnalyzedSong {
            id: song.id,
            file_id,
            loudness,
            audible,
            pending: false,
        },
        stamp,
        one_mix,
        tagged,
    })
}

/// Put the song of a play ahead of everything else, without waiting for it.
pub(super) fn feed(
    pool: &PgPool,
    account: Uuid,
    item: Uuid,
    file_id: Uuid,
    stamp: String,
    playing: bool,
    tagged: bool,
) {
    let pool = pool.clone();
    events::ask(account, file_id, item);
    tokio::spawn(async move {
        let wanted = now::Wanted {
            file_id,
            stamp,
            playing,
            tagged,
        };
        match now::want(&pool, &[wanted]).await {
            Ok(queued) if queued.is_empty() => events::forget(account, &[file_id]),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, %file_id, "could not queue the analysis of a played song");
            }
        }
    });
}
