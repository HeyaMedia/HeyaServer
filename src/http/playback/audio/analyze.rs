//! Songs that a client is about to play, so that what they lack is measured
//! first. A play asks for its own song by the way.
use super::*;
use crate::{
    http::{
        client::{audible_of, preferred_files, seen_items, with_pick},
        events,
    },
    sonic::now,
};
use std::collections::HashMap;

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
    /// How the song begins and ends, where that is measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    edges: Option<crate::sonic::edges::Known>,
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
    let mut found = read(&pool, &session, &req.items).await?;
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
    // A job can end between the read above and the question what is queued.
    // What it stored is then read again.
    let ended = found.iter().any(|song| {
        let answer = &song.answer;
        (!answer.loudness.known() || song.one_mix && !answer.audible.known())
            && !queued.contains(&answer.file_id)
            && wanted.iter().any(|w| w.file_id == answer.file_id)
    });
    if ended {
        found = read(&pool, &session, &req.items).await?;
    }
    for song in &found {
        if song.one_mix && song.answer.edges.is_none() {
            crate::sonic::ends::soon(&pool, song.answer.file_id, &song.stamp);
        }
    }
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

/// One row of a chosen file, with what analysis stored of it.
#[derive(sqlx::FromRow)]
struct Stored {
    id: Uuid,
    stamp: String,
    duration_ms: Option<i64>,
    loudness_lufs: Option<f32>,
    true_peak_dbtp: Option<f32>,
    analyzed_ms: Option<i64>,
    active_start_ms: Option<i64>,
    active_end_ms: Option<i64>,
    waveform_summary: Option<Vec<f32>>,
}

/// The songs that the account may play, each with its file and what is stored.
/// The others are left out, as if they were gone. A few statements read the
/// whole list. Only a pick and a file of a copy are looked up song by song.
async fn read(pool: &PgPool, session: &Session, songs: &[Song]) -> Result<Vec<Found>> {
    let ids: Vec<_> = songs.iter().map(|song| song.id).collect();
    // Each song with its album.
    let seen: HashMap<_, _> = seen_items(pool, session.user, &ids)
        .await?
        .into_iter()
        .filter(Item::is_track)
        .map(|item| (item.id, item.parent()))
        .collect();
    let mut own = HashMap::<Uuid, Vec<Uuid>>::new();
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT link.entity_id,f.id FROM entity_files link JOIN library_files f ON f.id=link.file_id
         WHERE link.entity_id=ANY($1) AND f.class='primary' AND f.status='ok'
         ORDER BY link.entity_id,link.part_number,f.id",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for (song, file) in rows {
        own.entry(song).or_default().push(file);
    }
    let picks = with_pick(pool, session.user, &ids).await?;
    // The preferred edition of each album in the list, read once per album.
    let mut unnamed = HashMap::<Uuid, Vec<Uuid>>::new();
    for song in songs.iter().filter(|song| song.file_id.is_none()) {
        if let Some(Some(album)) = seen.get(&song.id) {
            unnamed.entry(*album).or_default().push(song.id);
        }
    }
    let mut preferred = HashMap::<Uuid, Uuid>::new();
    for (album, tracks) in unnamed {
        preferred.extend(preferred_files(pool, session.user, album, &tracks).await?);
    }
    let mut chosen = Vec::with_capacity(songs.len());
    for song in songs {
        if !seen.contains_key(&song.id) {
            continue;
        }
        let own = own.get(&song.id).map(Vec::as_slice).unwrap_or_default();
        let picked = if picks.contains(&song.id) && !song.file_id.is_some_and(|f| own.contains(&f))
        {
            picked_file(pool, session.user, song.id).await?
        } else {
            None
        };
        let file = match song.file_id {
            Some(asked) if own.contains(&asked) => Some(asked),
            Some(asked) if picked.as_ref().is_some_and(|p| p.file_id == asked) => Some(asked),
            Some(asked) => copy_files(pool, session.user, song.id)
                .await?
                .iter()
                .any(|copy| copy.file_id == asked)
                .then_some(asked),
            None => picked
                .map(|picked| picked.file_id)
                .or_else(|| preferred.get(&song.id).copied())
                .or_else(|| own.first().copied()),
        };
        if let Some(file) = file {
            chosen.push((song.id, file));
        }
    }
    let files: Vec<_> = chosen.iter().map(|&(_, file)| file).collect();
    // The grant of each file's library and the account's limits apply here.
    let stored: Vec<Stored> = sqlx::query_as(source_access!(
        many "SELECT f.id,f.content_stamp AS stamp,f.duration_ms,
            p.analyzed_ms,p.active_start_ms,p.active_end_ms,p.waveform_summary,
            CASE WHEN p.model_version IN ($4,$5) AND f.class='primary' AND NOT f.inspection_pending
                AND NOT f.rescan_needed AND NOT f.verification_needed
                THEN p.loudness_lufs END AS loudness_lufs,
            CASE WHEN p.model_version IN ($4,$5) AND f.class='primary' AND NOT f.inspection_pending
                AND NOT f.rescan_needed AND NOT f.verification_needed
                THEN p.true_peak_dbtp END AS true_peak_dbtp",
        "LEFT JOIN sonic_analysis p ON p.file_id=f.id"
    ))
    .bind(&files)
    .bind(session.id)
    .bind(&session.digest)
    .bind(crate::sonic::VERSION)
    .bind(crate::sonic::basics::VERSION)
    .fetch_all(pool)
    .await?;
    let stored: HashMap<_, _> = stored.into_iter().map(|row| (row.id, row)).collect();
    let mut conn = pool.acquire().await?;
    let facts = crate::library::inventory::facts::load(&mut conn, &files)
        .await
        .map_err(ApiError::unavailable)?;
    drop(conn);
    let albums = crate::sonic::album::level_for_files(pool, &files).await?;
    let mut edges = crate::sonic::edges::known(pool, &files).await?;
    let mut found = Vec::with_capacity(chosen.len());
    for (id, file_id) in chosen {
        let (Some(row), Some(facts)) = (stored.get(&file_id), facts.get(&file_id)) else {
            continue;
        };
        // A file that was never read is read now, as playing it would.
        let probe = if facts.probe["pending"] == true {
            match source(pool, session, file_id).await {
                Ok(source) => source.probe,
                Err(_) => continue,
            }
        } else {
            facts.probe.clone()
        };
        let mut audio = probe["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|stream| stream["codec_type"] == "audio");
        let Some(stream) = audio.next() else {
            continue;
        };
        let one_mix = audio.next().is_none();
        let (mut loudness, _) = loudness::describe(&probe, stream, false);
        let tagged = loudness.known();
        let measured = crate::sonic::mix_of(row.loudness_lufs, row.true_peak_dbtp);
        loudness.with_stored(&probe, measured, albums.get(&file_id).copied());
        let audible = if one_mix {
            let shape = match (
                row.analyzed_ms,
                row.active_start_ms,
                row.active_end_ms,
                row.waveform_summary.clone(),
            ) {
                (Some(analyzed), Some(start), Some(stop), Some(shape)) if !shape.is_empty() => {
                    Some((analyzed, start, stop, shape))
                }
                _ => None,
            };
            let length = row.duration_ms.unwrap_or_default();
            audible_of(shape, file_id, &row.stamp, length).await
        } else {
            Audible::default()
        };
        found.push(Found {
            answer: AnalyzedSong {
                id,
                file_id,
                loudness,
                audible,
                edges: if one_mix {
                    edges.remove(&file_id)
                } else {
                    None
                },
                pending: false,
            },
            stamp: row.stamp.clone(),
            one_mix,
            tagged,
        });
    }
    Ok(found)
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
