//! Guest DJs: short runs of songs that the player places after the current one.
//! `profile::dj` decides when to ask for them.

use std::collections::HashSet;

use rand_core::{OsRng, RngCore};
use sqlx::PgConnection;

use super::mixes::Track;
use super::*;

const ARTIST_POOL: i64 = 400;
const ERA_YEARS: i32 = 2;
/// Scores this close count as equal, so a DJ varies between visits.
const TIE: f32 = 0.02;
const RELAXED: f32 = 0.55;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::http) enum GuestDj {
    /// The closest sound by another artist.
    Echo,
    /// Similar songs weighted by the listener's taste.
    Flow,
    /// Steps from the seed toward another song, or toward a calmer one.
    Voyage,
    /// One more from the seed's artist, favorites first.
    Encore,
    /// The seed artist's songs closest to it in sound.
    Spotlight,
    /// Songs released within two years of the seed.
    Timewarp,
}

async fn track(conn: &mut PgConnection, user: Uuid, id: Uuid) -> Result<search::Seed, ApiError> {
    let seed = search::seed(conn, user, id).await?;
    if seed.kind != search::Kind::Track {
        return Err(hidden());
    }
    Ok(seed)
}

impl GuestDj {
    /// The name the queue stores and clients send.
    pub(in crate::http) fn name(self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::Flow => "flow",
            Self::Voyage => "voyage",
            Self::Encore => "encore",
            Self::Spotlight => "spotlight",
            Self::Timewarp => "timewarp",
        }
    }
}

/// Up to `limit` songs in a DJ's style to play after `seed`. `toward` is the song
/// that follows them, for Voyage.
pub(in crate::http) async fn dj_picks(
    pool: &PgPool,
    user: Uuid,
    dj: GuestDj,
    seed: Uuid,
    toward: Option<Uuid>,
    mut excluded: Vec<Uuid>,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(pool).await?;
    let seed = track(&mut tx, user, seed).await?;
    excluded.push(seed.id);
    let need = limit;
    // Voyage walks step by step, and Encore begins with the favorites. The
    // others take the songs that a player can mix from a few that they chose.
    let flows = !matches!(dj, GuestDj::Voyage | GuestDj::Encore);
    let limit = if flows { need.max(flow::BATCH) } else { need };
    let mut ids = match dj {
        GuestDj::Flow => Vec::new(),
        GuestDj::Voyage => {
            let toward = match toward {
                Some(id) => Some(track(&mut tx, user, id).await?),
                None => None,
            };
            excluded.extend(toward.iter().map(|seed| seed.id));
            let start = draw::around(&mut tx, user, &seed).await?.center;
            let end = match &toward {
                Some(seed) => draw::around(&mut tx, user, seed).await?.center,
                None => None,
            };
            let ends = (start, toward.is_some().then_some(end));
            voyage(&mut tx, user, &seed, ends, &excluded, limit).await?
        }
        dj => {
            let ranked = rank(&mut tx, user, dj, &seed, &excluded).await?;
            // An artist's songs can run out within a day. The others need not repeat one.
            let recent = matches!(dj, GuestDj::Echo | GuestDj::Timewarp);
            finish(&mut tx, user, ranked, &excluded, recent, limit).await?
        }
    };
    // Without analysis or a release year there is still music like the seed.
    if ids.len() < limit && !matches!(dj, GuestDj::Encore | GuestDj::Spotlight) {
        excluded.extend(&ids);
        let (ranked, _) = mixes::rank(&mut tx, user, Mix::Radio, Some(&seed)).await?;
        let rest = finish(&mut tx, user, ranked, &excluded, false, limit - ids.len()).await?;
        ids.extend(rest);
    }
    if flows {
        ids = flow::ordered(&mut tx, user, Some(seed.id), ids).await?;
        ids.truncate(need);
    }
    tx.commit().await?;
    Ok(ids)
}

fn jitter() -> f32 {
    OsRng.next_u32() as f32 / u32::MAX as f32 * TIE
}

/// Keep songs of a playable length, one for each recording, best first.
async fn finish(
    conn: &mut PgConnection,
    user: Uuid,
    mut ranked: Vec<(Track, f32)>,
    excluded: &[Uuid],
    recent: bool,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let ids: Vec<_> = ranked.iter().map(|(track, _)| track.id).collect();
    // Skits and hour-long mixes break a run. An unknown length passes.
    let fitting: HashSet<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE id = ANY($1)
         AND coalesce(duration_ms, 180000) BETWEEN 60000 AND 1200000",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    ranked.retain(|(track, _)| fitting.contains(&track.id) && !excluded.contains(&track.id));
    let blocked = mixes::blocked_recordings(conn, user, excluded, recent).await?;
    Ok(mixes::select(ranked, limit, blocked, None))
}

async fn rank(
    conn: &mut PgConnection,
    user: Uuid,
    dj: GuestDj,
    seed: &search::Seed,
    excluded: &[Uuid],
) -> Result<Vec<(Track, f32)>, ApiError> {
    let around = draw::around(conn, user, seed).await?;
    let center = around.center;
    if dj == GuestDj::Echo {
        let own = mixes::tracks(conn, user, &[seed.id]).await?;
        let (mut scores, _) =
            mixes::neighbor_scores(conn, user, center.as_deref(), excluded).await?;
        for (track, score) in around.kin {
            scores.entry(track.id).or_insert(score);
        }
        let ids: Vec<_> = scores.keys().copied().collect();
        return Ok(mixes::tracks(conn, user, &ids)
            .await?
            .into_iter()
            .filter(|track| {
                own.first()
                    .is_none_or(|own| !own.song.shares_people(&track.song))
            })
            .map(|track| {
                let score = scores[&track.id] + jitter();
                (track, score)
            })
            .collect());
    }
    let pool = if dj == GuestDj::Timewarp {
        let Some(&year) = mixes::years(conn, &[seed.id]).await?.get(&seed.id) else {
            return Ok(Vec::new());
        };
        let years = year - ERA_YEARS..=year + ERA_YEARS;
        let mut ids = era(conn, user, &years).await?;
        let (scores, _) = mixes::neighbor_scores(conn, user, center.as_deref(), excluded).await?;
        ids.extend(scores.into_keys());
        ids.sort_unstable();
        ids.dedup();
        let released = mixes::years(conn, &ids).await?;
        ids.retain(|id| released.get(id).is_some_and(|year| years.contains(year)));
        ids
    } else {
        sqlx::query_scalar(
            "SELECT t.id FROM entities s JOIN entities a ON a.id = s.parent_id
             JOIN entities b ON b.parent_id = a.parent_id AND b.kind = 'album' AND b.available
             JOIN entities t ON t.parent_id = b.id AND t.kind = 'track' AND t.available
             WHERE s.id = $1 ORDER BY random() LIMIT $2",
        )
        .bind(seed.id)
        .bind(ARTIST_POOL)
        .fetch_all(&mut *conn)
        .await?
    };
    let tracks = mixes::tracks(conn, user, &pool).await?;
    if dj == GuestDj::Encore {
        return Ok(tracks
            .into_iter()
            .map(|track| {
                let plays = track.play_count.clamp(0, 20) as f32 / 20.0;
                let score = track.feedback() + plays + jitter() * 15.0;
                (track, score)
            })
            .collect());
    }
    let sounds = sounds(conn, &tracks).await?;
    Ok(tracks
        .into_iter()
        .map(|track| {
            let near = center.as_deref().zip(sounds.get(&track.file_id));
            let score = near.map_or(0.0, |(center, sound)| search::cosine(center, sound));
            (track, score + jitter())
        })
        .collect())
}

async fn sounds(
    conn: &mut PgConnection,
    tracks: &[Track],
) -> Result<std::collections::HashMap<Uuid, Vec<f32>>, ApiError> {
    let files: Vec<_> = tracks.iter().map(|track| track.file_id).collect();
    Ok(mixes::embeddings(conn, &files)
        .await?
        .into_iter()
        .filter_map(|(file, vector)| Some((file, search::normalize(vector)?)))
        .collect())
}

/// Songs from random albums of each year.
async fn era(
    conn: &mut PgConnection,
    user: Uuid,
    years: &std::ops::RangeInclusive<i32>,
) -> Result<Vec<Uuid>, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT t.id FROM library_access g JOIN libraries l ON l.id = g.library_id
         CROSS JOIN generate_series($2::integer, $3::integer) release(year)
         CROSS JOIN LATERAL (
             SELECT id FROM entities WHERE library_id = l.id AND kind = 'album' AND available
               AND year = release.year ORDER BY random() LIMIT 24
         ) a CROSS JOIN LATERAL (
             SELECT id FROM entities WHERE parent_id = a.id AND kind = 'track' AND available
             ORDER BY id LIMIT 8
         ) t WHERE g.account_id = $1 AND l.kind = 'music' AND l.removed_at IS NULL",
    )
    .bind(user)
    .bind(years.start())
    .bind(years.end())
    .fetch_all(conn)
    .await?)
}

/// An explicit journey keeps both endpoints. Never substitute radio when
/// one endpoint lacks analysis or the two IDs are copies of one recording.
pub(super) async fn journey(
    conn: &mut PgConnection,
    user: Uuid,
    from: Uuid,
    to: Uuid,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let first = track(conn, user, from).await?;
    let last = track(conn, user, to).await?;
    let ends = mixes::tracks(conn, user, &[from, to]).await?;
    let mut blocked = mixes::blocked_recordings(conn, user, &[], false).await?;
    // Two mixes of one song were chosen on purpose. Two copies lead nowhere.
    if ends.len() != 2 || ends.iter().any(|song| blocked.has_copy(song)) {
        return Ok(Vec::new());
    }
    blocked.reserve(&ends[0]);
    if blocked.has_copy(&ends[1]) {
        return Ok(Vec::new());
    }
    let start = search::seed_center(conn, &first).await?;
    let end = search::seed_center(conn, &last).await?;
    let sounds = (start, Some(end));
    let mut middle = voyage(conn, user, &first, sounds, &[from, to], limit - 2).await?;
    if !middle.is_empty() {
        middle.insert(0, from);
        middle.push(to);
    }
    Ok(middle)
}

/// Walk between two sounds in even steps. Without a destination, end on a calm
/// song near the seed. A sound that is not known ends the walk before it begins.
async fn voyage(
    conn: &mut PgConnection,
    user: Uuid,
    seed: &search::Seed,
    (start, toward): (Option<Vec<f32>>, Option<Option<Vec<f32>>>),
    excluded: &[Uuid],
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let Some(start) = start else {
        return Ok(Vec::new());
    };
    let (end, calm) = match toward {
        Some(end) => (end, None),
        None => match calm(conn, user, &start, excluded).await? {
            Some((id, sound)) => (Some(sound), Some(id)),
            None => (None, None),
        },
    };
    let Some(end) = end else {
        return Ok(Vec::new());
    };
    let steps = limit.saturating_sub(usize::from(calm.is_some()));
    if steps == 0 {
        return Ok(calm.into_iter().take(limit).collect());
    }
    let mut excluded = excluded.to_vec();
    excluded.extend(calm);
    // Small libraries need one complete read. For larger ones take bounded
    // index samples along the path, independent of the requested mix length.
    let mut scores = std::collections::HashMap::new();
    for ratio in [0.5, 0.2, 0.8] {
        let Some(point) =
            search::center([(start.clone(), 1.0 - ratio), (end.clone(), ratio)].into_iter())
        else {
            continue;
        };
        let rows = search::neighbors(conn, user, &point).await?;
        let approximate = rows.iter().any(|row| row.approximate);
        for row in rows {
            if excluded.contains(&row.id) || scores.contains_key(&row.id) {
                continue;
            }
            if let Some(vector) = search::normalize(row.embedding) {
                scores.insert(
                    row.id,
                    (
                        search::cosine(&start, &vector),
                        search::cosine(&end, &vector),
                    ),
                );
            }
        }
        if !approximate || steps == 1 {
            break;
        }
    }
    let near: Vec<_> = scores.keys().copied().collect();
    let fitting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE id=ANY($1)
         AND coalesce(duration_ms,180000) BETWEEN 60000 AND 1200000",
    )
    .bind(near)
    .fetch_all(&mut *conn)
    .await?;
    let mut ranked: Vec<_> = mixes::tracks(conn, user, &fitting)
        .await?
        .into_iter()
        .map(|track| (track, 0.0))
        .collect();
    let mut blocked = mixes::blocked_recordings(conn, user, &excluded, true).await?;
    let head = mixes::tracks(conn, user, &[seed.id]).await?;
    let overlap = search::cosine(&start, &end);
    // Dot products are linear. Interpolate the two precomputed scores and
    // divide by the length of the interpolated unit vectors at each step.
    let mut ids = mixes::select_steps(&mut ranked, steps, &mut blocked, head.first(), |i, t, _| {
        let r = (i + 1) as f32 / (steps + 1) as f32;
        let (a, b) = scores[&t.id];
        let norm = (1.0 - 2.0 * r * (1.0 - r) * (1.0 - overlap)).sqrt();
        let similarity = ((1.0 - r) * a + r * b) / norm;
        if similarity >= search::MIN_SIMILARITY {
            similarity
        } else {
            f32::NEG_INFINITY
        }
    });
    ids.extend(calm);
    Ok(ids)
}

async fn calm(
    conn: &mut PgConnection,
    user: Uuid,
    start: &[f32],
    excluded: &[Uuid],
) -> Result<Option<(Uuid, Vec<f32>)>, ApiError> {
    let (scores, _) = mixes::neighbor_scores(conn, user, Some(start), excluded).await?;
    let near: Vec<_> = scores.keys().copied().collect();
    let tracks = mixes::tracks(conn, user, &near).await?;
    let files: Vec<_> = tracks.iter().map(|track| track.file_id).collect();
    let relaxed: std::collections::HashMap<Uuid, f32> = sqlx::query_as::<_, (Uuid, f32)>(
        "SELECT p.file_id, tag.score FROM sonic_analysis p
         CROSS JOIN LATERAL unnest(p.tags, p.tag_scores) AS tag(name, score)
         WHERE p.file_id = ANY($1) AND p.model_version = $2
           AND tag.name = 'mood_relaxed' AND tag.score >= $3",
    )
    .bind(files)
    .bind(VERSION)
    .bind(RELAXED)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let ranked = tracks
        .iter()
        .filter_map(|track| {
            let score = scores[&track.id] + relaxed.get(&track.file_id)? * 0.35;
            Some((track.clone(), score + jitter()))
        })
        .collect();
    let Some(&id) = finish(conn, user, ranked, excluded, true, 1).await?.first() else {
        return Ok(None);
    };
    let Some(track) = tracks.into_iter().find(|track| track.id == id) else {
        return Ok(None);
    };
    let sound = sounds(conn, std::slice::from_ref(&track))
        .await?
        .remove(&track.file_id);
    Ok(sound.map(|sound| (id, sound)))
}
