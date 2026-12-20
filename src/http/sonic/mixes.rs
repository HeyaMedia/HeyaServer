use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ApiError, VERSION, search};

const RECENT_SAMPLES: i64 = 256;
const TASTE_SAMPLES: usize = 32;
const REDISCOVER_DAYS: f32 = 30.0;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mix {
    Daily,
    Favorites,
    Rediscover,
    Discovery,
    Radio,
}

impl Mix {
    fn id(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Favorites => "favorites",
            Self::Rediscover => "rediscover",
            Self::Discovery => "discovery",
            Self::Radio => "radio",
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MixOption {
    id: Mix,
    title: &'static str,
    description: &'static str,
    available: bool,
}

#[derive(sqlx::FromRow)]
struct Track {
    id: Uuid,
    album: Uuid,
    artist: Uuid,
    stamp: String,
    recording: Option<String>,
    fingerprint: Option<Vec<u8>>,
    age: Option<f32>,
    finished: bool,
    loved: bool,
    liked: bool,
}

impl Track {
    fn positive(&self) -> bool {
        self.loved || self.liked
    }

    fn feedback(&self) -> f32 {
        f32::from(self.loved) * 1.5 + f32::from(self.liked)
    }

    fn taste(&self) -> f32 {
        let recency = self.age.map_or(0.0, |days| 1.0 / (1.0 + days / 30.0));
        self.feedback() + recency + f32::from(self.finished) * recency * 0.5
    }
}

macro_rules! tracks_with {
    ($candidates:literal, $version:literal) => {
        concat!($candidates, "
     SELECT i.id, a.id AS album,
        CASE WHEN r.ids->>'musicbrainz' ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
             AND r.ids->>'musicbrainz'<>'00000000-0000-0000-0000-000000000000'
             THEN (r.ids->>'musicbrainz')::uuid ELSE r.id END AS artist,
        active.stamp, nullif(lower(i.ids->>'musicbrainz'), '') AS recording,
        sha256(nullif(sp.fingerprint, ''::bytea)) AS fingerprint,
        CASE WHEN p.position > 0 OR p.finished OR p.reading_state#>>'{music,last_played_at}' IS NOT NULL THEN
            (extract(epoch FROM greatest(now() - greatest(p.updated_at,
                (p.reading_state#>>'{music,last_played_at}')::timestamptz), interval '0')) / 86400)::real END AS age,
        coalesce(p.finished, false) AS finished,
        EXISTS(SELECT FROM profile_entry e WHERE e.account_id = $1 AND e.section = 'loved'
            AND e.item_id = i.id AND e.value = 'true'::jsonb) AS loved,
        EXISTS(SELECT FROM profile_entry e WHERE e.account_id = $1 AND e.section = 'reactions'
            AND e.item_id = i.id AND e.value = '1'::jsonb) AS liked
     FROM candidates c JOIN media_item i ON i.id = c.id AND i.available AND i.kind = 'track'
     JOIN library_access g ON g.library_id = i.library_id AND g.account_id = $1
     JOIN library l ON l.id = i.library_id AND l.kind = 'music'
     JOIN media_item a ON a.id = i.parent_id AND a.library_id = i.library_id
         AND a.available AND a.kind = 'album'
     JOIN media_item r ON r.id = a.parent_id AND r.library_id = i.library_id
         AND r.available AND r.kind = 'artist'
     LEFT JOIN media_progress p ON p.account_id = $1 AND p.item_id = i.id AND p.unit = 'ms'
     CROSS JOIN LATERAL (
         SELECT f.stamp FROM media_source s JOIN library_file f ON f.id = s.file_id
         WHERE s.item_id = i.id AND f.library_id = i.library_id
             AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe)
             AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
         ORDER BY s.position, f.id LIMIT 1
     ) active
     LEFT JOIN sonic_profile sp ON sp.stamp=active.stamp AND sp.version=", $version, "
     WHERE NOT EXISTS(SELECT FROM profile_entry e WHERE e.account_id = $1 AND e.section = 'reactions'
         AND e.item_id = i.id AND e.value = '-1'::jsonb)")
    };
}

async fn evidence(conn: &mut PgConnection, user: Uuid, mix: Mix) -> Result<Vec<Track>, ApiError> {
    let query = tracks_with!(
        "WITH played AS MATERIALIZED (
             SELECT p.item_id AS id FROM media_progress p
             JOIN media_item i ON i.id = p.item_id AND i.available AND i.kind = 'track'
             JOIN library_access g ON g.library_id = i.library_id AND g.account_id = p.account_id
             WHERE p.account_id = $1 AND p.unit = 'ms'
                 AND (p.position > 0 OR p.finished OR p.reading_state#>>'{music,last_played_at}' IS NOT NULL)
                 AND ($2 <> 'rediscover' OR p.updated_at < now() - interval '30 days')
                 AND $2 <> 'favorites'
             ORDER BY p.updated_at DESC, p.item_id DESC LIMIT $3
         ), positive AS MATERIALIZED (
             SELECT e.item_id AS id FROM (VALUES ('loved', 'true'::jsonb), ('reactions', '1'::jsonb)) f(section, value)
             CROSS JOIN LATERAL (
                 SELECT e.item_id FROM profile_entry e
                 JOIN media_item i ON i.id = e.item_id AND i.available AND i.kind = 'track'
                 JOIN library_access g ON g.library_id = i.library_id AND g.account_id = e.account_id
                 WHERE e.account_id = $1 AND e.item_id IS NOT NULL AND $2 <> 'rediscover'
                     AND e.section = f.section AND e.section IN ('loved', 'reactions') AND e.value = f.value
                 ORDER BY e.updated_at DESC, e.key LIMIT $3
             ) e
         ), candidates AS (SELECT id FROM played UNION SELECT id FROM positive)", "$4"
    );
    Ok(sqlx::query_as(query)
        .bind(user)
        .bind(mix.id())
        .bind(RECENT_SAMPLES)
        .bind(VERSION)
        .fetch_all(conn)
        .await?)
}

async fn tracks(conn: &mut PgConnection, user: Uuid, ids: &[Uuid]) -> Result<Vec<Track>, ApiError> {
    let query = tracks_with!("WITH candidates AS (SELECT unnest($2::uuid[]) AS id)", "$3");
    Ok(sqlx::query_as(query)
        .bind(user)
        .bind(ids)
        .bind(VERSION)
        .fetch_all(conn)
        .await?)
}

fn taste_stamps(evidence: &[Track]) -> HashMap<&str, f32> {
    let mut ranked: Vec<_> = evidence.iter().collect();
    ranked.sort_by(|a, b| b.taste().total_cmp(&a.taste()).then(a.id.cmp(&b.id)));
    let mut by_artist = HashMap::new();
    let mut stamps = HashMap::new();
    for track in ranked {
        let count = by_artist.entry(track.artist).or_insert(0);
        if *count < 4 && !stamps.contains_key(track.stamp.as_str()) {
            *count += 1;
            stamps.insert(track.stamp.as_str(), track.taste().max(0.25));
            if stamps.len() == TASTE_SAMPLES {
                break;
            }
        }
    }
    stamps
}

async fn taste_center(
    conn: &mut PgConnection,
    evidence: &[Track],
) -> Result<Option<Vec<f32>>, ApiError> {
    let stamps = taste_stamps(evidence);
    if stamps.is_empty() {
        return Ok(None);
    }
    let profiles: Vec<(String, Vec<f32>)> = sqlx::query_as(
        "SELECT stamp, embedding FROM sonic_profile
         WHERE stamp = ANY($1) AND version = $2 AND embedding IS NOT NULL ORDER BY stamp",
    )
    .bind(stamps.keys().copied().collect::<Vec<_>>())
    .bind(VERSION)
    .fetch_all(conn)
    .await?;
    Ok(search::center(
        profiles
            .into_iter()
            .map(|(stamp, vector)| (vector, stamps[stamp.as_str()])),
    ))
}

pub(super) async fn options(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Vec<MixOption>, ApiError> {
    let signals = evidence(conn, user, Mix::Daily).await?;
    let favorites = signals.iter().any(Track::positive);
    let rediscover = !evidence(conn, user, Mix::Rediscover).await?.is_empty();
    let stamps: Vec<_> = taste_stamps(&signals).into_keys().collect();
    let discovery = !stamps.is_empty()
        && sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM sonic_projection WHERE stamp = ANY($1) AND version = $2)",
        )
        .bind(stamps)
        .bind(VERSION)
        .fetch_one(conn)
        .await?;
    Ok([
        (
            Mix::Daily,
            "Daily mix",
            "Music you play and tracks with a similar sound.",
            !signals.is_empty(),
        ),
        (
            Mix::Favorites,
            "Favorites mix",
            "Tracks you love or gave a thumbs up.",
            favorites,
        ),
        (
            Mix::Rediscover,
            "Rediscover",
            "Return to tracks you played at least 30 days ago.",
            rediscover,
        ),
        (
            Mix::Discovery,
            "Discovery mix",
            "Hear tracks near your taste that you have yet to play.",
            discovery,
        ),
    ]
    .into_iter()
    .map(|(id, title, description, available)| MixOption {
        id,
        title,
        description,
        available,
    })
    .collect())
}

pub(super) async fn queue(
    conn: &mut PgConnection,
    user: Uuid,
    mix: Mix,
    seed: Option<search::Seed>,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let (ranked, _) = rank(conn, user, mix, seed.as_ref()).await?;
    let excluded: Vec<_> = seed.iter().map(|seed| seed.id).collect();
    let blocked = blocked_recordings(conn, user, &excluded, false).await?;
    Ok(select(ranked, limit, blocked, None))
}

async fn rank(
    conn: &mut PgConnection,
    user: Uuid,
    mix: Mix,
    seed: Option<&search::Seed>,
) -> Result<(Vec<(Track, f32)>, bool), ApiError> {
    let mut approximate = seed.is_none_or(|s| s.kind != search::Kind::Track);
    let (direct, center) = if let Some(seed) = seed {
        (Vec::new(), search::seed_center(conn, seed).await?)
    } else {
        let direct = evidence(conn, user, mix).await?;
        let center = if matches!(mix, Mix::Daily | Mix::Discovery) {
            taste_center(conn, &direct).await?
        } else {
            None
        };
        (direct, center)
    };

    let mut scores = HashMap::<Uuid, f32>::new();
    if let Some(center) = center {
        for row in search::neighbors(conn, user, &center).await? {
            approximate |= row.approximate;
            if seed
                .as_ref()
                .is_some_and(|s| s.kind == search::Kind::Track && s.id == row.id)
            {
                continue;
            }
            if let Some(embedding) = search::normalize(row.embedding) {
                let similarity = search::cosine(&center, &embedding);
                if similarity >= search::MIN_SIMILARITY {
                    scores
                        .entry(row.id)
                        .and_modify(|score| *score = score.max(similarity))
                        .or_insert(similarity);
                }
            }
        }
    }

    let mut candidates: HashMap<_, _> = if mix == Mix::Discovery {
        HashMap::new()
    } else {
        direct.into_iter().map(|track| (track.id, track)).collect()
    };
    if !scores.is_empty() {
        let missing: Vec<_> = scores
            .keys()
            .filter(|id| !candidates.contains_key(id))
            .copied()
            .collect();
        if !missing.is_empty() {
            candidates.extend(
                tracks(conn, user, &missing)
                    .await?
                    .into_iter()
                    .map(|track| (track.id, track)),
            );
        }
    }

    let ranked = candidates
        .into_values()
        .filter_map(|track| {
            let nearby = scores.get(&track.id).copied().unwrap_or_default();
            let score = match mix {
                Mix::Daily => track.taste() + nearby,
                Mix::Favorites if track.positive() => track.taste(),
                Mix::Rediscover => track.feedback() + (track.age? / REDISCOVER_DAYS).min(4.0),
                Mix::Discovery if track.age.is_none() && !track.positive() => nearby,
                Mix::Radio => {
                    nearby + track.feedback() * 0.12
                        - track
                            .age
                            .map_or(0.0, |age| (1.0 - age / 14.0).max(0.0) * 0.15)
                }
                _ => return None,
            };
            Some((track, score))
        })
        .collect();
    Ok((ranked, approximate))
}

/// Recompute against the current grants and queue on each page. An absent
/// seed selects listener history. A revoked seed must never become history.
pub(in crate::http) async fn extend_music(
    conn: &mut PgConnection,
    user: Uuid,
    seed: Option<Uuid>,
    visible: &[Uuid],
    excluded: &[Uuid],
    limit: usize,
) -> Result<(Vec<Uuid>, bool), ApiError> {
    let _slot = super::search_slot()?;
    let seed = match seed {
        Some(id) => Some(search::seed(conn, user, id).await?),
        None => None,
    };
    let mode = if seed.is_some() { Mix::Radio } else { Mix::Daily };
    let (mut ranked, approximate) = rank(conn, user, mode, seed.as_ref()).await?;
    ranked.retain(|(track, _)| !excluded.contains(&track.id) && track.age.is_none_or(|days| days >= 1.0));
    let blocked = blocked_recordings(conn, user, excluded, true).await?;
    let tail = tracks(conn, user, &visible[visible.len().saturating_sub(1)..]).await?;
    let ids = select(ranked, limit, blocked, tail.first());
    Ok((ids, approximate))
}

pub(super) async fn unique_neighbors(
    conn: &mut PgConnection, user: Uuid, seed: Uuid, results: &mut Vec<search::SimilarItem>,
) -> Result<(), ApiError> {
    let mut blocked = blocked_recordings(conn, user, &[seed], false).await?;
    let ids: Vec<_> = results.iter().map(|item| item.id).collect();
    let mut eligible: HashMap<_, _> = tracks(conn, user, &ids).await?.into_iter().map(|t| (t.id, t)).collect();
    results.retain(|item| {
        let Some(track) = eligible.remove(&item.id) else { return false };
        if blocked.contains(&track) { return false; }
        blocked.stamps.insert(track.stamp);
        blocked.recordings.extend(track.recording);
        blocked.fingerprints.extend(track.fingerprint);
        true
    });
    Ok(())
}

pub(super) async fn feature_matches(
    conn: &mut PgConnection, user: Uuid, scores: &HashMap<Uuid, f32>,
) -> Result<Vec<Uuid>, ApiError> {
    let ids: Vec<_> = scores.keys().copied().collect();
    let ranked = tracks(conn, user, &ids).await?.into_iter()
        .map(|track| { let score = scores[&track.id]; (track, score) }).collect();
    let blocked = blocked_recordings(conn, user, &[], false).await?;
    Ok(select(ranked, 30, blocked, None))
}

#[derive(Default)]
struct Recordings {
    stamps: HashSet<String>,
    recordings: HashSet<String>,
    fingerprints: HashSet<Vec<u8>>,
}

impl Recordings {
    fn contains(&self, track: &Track) -> bool {
        self.stamps.contains(&track.stamp)
            || track.recording.as_ref().is_some_and(|id| self.recordings.contains(id))
            || track.fingerprint.as_ref().is_some_and(|id| self.fingerprints.contains(id))
    }
}

async fn blocked_recordings(
    conn: &mut PgConnection, user: Uuid, excluded: &[Uuid], recent: bool,
) -> Result<Recordings, ApiError> {
    let rows: Vec<(String, Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "WITH blocked AS (
            SELECT unnest($2::uuid[]) AS id
            UNION SELECT item_id FROM profile_entry WHERE account_id=$1
                AND section='reactions' AND value='-1'::jsonb
            UNION SELECT item_id FROM media_progress WHERE account_id=$1 AND $3
                AND unit='ms' AND (position>0 OR finished OR reading_state#>>'{music,last_played_at}' IS NOT NULL)
                AND updated_at > now()-interval '1 day'
         ) SELECT f.stamp, nullif(lower(t.ids->>'musicbrainz'), ''),
                  sha256(nullif(p.fingerprint, ''::bytea))
           FROM blocked b JOIN media_item t ON t.id=b.id AND t.kind='track'
           JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
           JOIN media_source s ON s.item_id=t.id
           JOIN library_file f ON f.id=s.file_id AND f.library_id=t.library_id
           LEFT JOIN sonic_profile p ON p.stamp=f.stamp AND p.version=$4",
    ).bind(user).bind(excluded).bind(recent).bind(VERSION).fetch_all(conn).await?;
    let mut blocked = Recordings::default();
    for (stamp, recording, fingerprint) in rows {
        blocked.stamps.insert(stamp);
        blocked.recordings.extend(recording);
        blocked.fingerprints.extend(fingerprint);
    }
    Ok(blocked)
}

fn select(
    mut ranked: Vec<(Track, f32)>, limit: usize, mut blocked: Recordings, tail: Option<&Track>,
) -> Vec<Uuid> {
    let mut selected = Vec::new();
    let mut artists = HashMap::<Uuid, u32>::new();
    let mut albums = HashMap::<Uuid, u32>::new();
    let mut previous = tail.map(|track| track.artist);
    if let Some(track) = tail {
        albums.insert(track.album, 1);
        artists.insert(track.artist, 1);
    }
    while selected.len() < limit {
        let best = ranked
            .iter()
            .enumerate()
            .filter(|(_, (track, _))| !blocked.contains(track))
            .max_by(|(_, (a, score_a)), (_, (b, score_b))| {
                let rank = |track: &Track, score: f32| {
                    score
                        - artists.get(&track.artist).copied().unwrap_or_default() as f32 * 0.28
                        - albums.get(&track.album).copied().unwrap_or_default() as f32 * 0.4
                };
                (Some(a.artist) != previous)
                    .cmp(&(Some(b.artist) != previous))
                    .then_with(|| rank(a, *score_a).total_cmp(&rank(b, *score_b)))
                    .then(b.id.cmp(&a.id))
            });
        let Some((index, _)) = best else { break };
        let (track, _) = ranked.swap_remove(index);
        previous = Some(track.artist);
        *artists.entry(track.artist).or_default() += 1;
        *albums.entry(track.album).or_default() += 1;
        blocked.stamps.insert(track.stamp);
        blocked.recordings.extend(track.recording);
        blocked.fingerprints.extend(track.fingerprint);
        selected.push(track.id);
    }
    selected
}
