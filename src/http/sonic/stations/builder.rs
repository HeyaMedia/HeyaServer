//! The mix builder. One to ten seeds give an ordered preview that the client
//! saves or plays with the profile operations. Similarity comes from
//! `search` and `mixes`; the running order comes from `mixes::select_steps`.

use std::collections::{BTreeMap, HashMap, HashSet};

use futures_util::{StreamExt, TryStreamExt, stream};

use super::seeds::{MusicLabelKind, genre_tracks, item_tracks, label_key, labels};
use super::*;
use crate::http::client::{Item, song_items};

const MAX_SEEDS: usize = 10;
/// A queue and a playlist operation each take this many songs.
const MAX_SONGS: usize = 500;
const MAX_MINUTES: u32 = 1440;
const MAX_EXCLUDED: usize = 500;
const MAX_GENRE_BYTES: usize = 200;
/// Seeds whose sound is searched at the same time.
const SEARCHES: usize = 4;
/// Candidates that each seed keeps for the running order.
const POOL: std::ops::RangeInclusive<usize> = 100..=400;
/// How far the shuffle seed moves a score.
const SPREAD: f32 = 0.15;
/// Lifts the songs of the seed whose turn it is.
const TURN: f32 = 1.0;
/// A genre with fewer songs also searches a sample of file tags.
const FEW_IN_GENRE: usize = 100;
/// Catalog entries with a genre that a genre lookup reads.
const GENRE_MATCHES: i64 = 768;

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PreviewSeed {
    Track { id: Uuid },
    Album { id: Uuid },
    Artist { id: Uuid },
    Genre { value: String },
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Exclude {
    #[serde(default)]
    tracks: Vec<Uuid>,
    #[serde(default)]
    albums: Vec<Uuid>,
    #[serde(default)]
    artists: Vec<Uuid>,
    #[serde(default)]
    genres: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MixPreviewRequest {
    /// One to ten seeds. The kinds may differ.
    seeds: Vec<PreviewSeed>,
    /// Number of songs, up to 500. Send this or `minutes`. The default is 50 songs.
    songs: Option<usize>,
    /// Length in minutes, up to 1440. The list still stops at 500 songs.
    minutes: Option<u32>,
    #[serde(default)]
    exclude: Exclude,
    /// The same value gives the same list while the library is unchanged.
    #[serde(default)]
    shuffle_seed: u32,
}

/// Why a song is in the list.
#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Match {
    /// The seed song itself.
    Seed,
    /// A song of the seed album.
    SeedAlbum,
    /// A song of the seed artist.
    SeedArtist,
    /// It sounds like the seed.
    Sound,
    /// By the artist of the seed song or album.
    SameArtist,
    /// By an artist who shares a credit with the seed's artist.
    RelatedArtist,
    /// It has the seed genre, or a genre of the seed.
    Genre,
}

#[derive(Serialize, JsonSchema)]
struct Reason {
    /// Position of the seed in the request, from zero.
    seed: usize,
    r#match: Match,
}

#[derive(Serialize, JsonSchema)]
struct PreviewSong {
    id: Uuid,
    duration_ms: i64,
    reason: Reason,
}

#[derive(Serialize, JsonSchema)]
struct SeedReport {
    /// The seed has sonic analysis. Without it, its songs come from metadata.
    sound: bool,
    /// Songs in the list that this seed brought.
    songs: usize,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Analysis {
    /// Every seed has sonic analysis.
    Sound,
    /// Some seeds have none.
    Partial,
    /// No seed has any. Genre, artist and credits chose the songs.
    Metadata,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MixPreview {
    /// The list in playing order. Save or play exactly these IDs.
    songs: Vec<PreviewSong>,
    /// Display records of the songs, their albums and their artists.
    items: Vec<Item>,
    duration_ms: i64,
    /// False when the library ran out before the requested length.
    complete: bool,
    analysis: Analysis,
    /// One entry for each requested seed, in request order.
    seeds: Vec<SeedReport>,
    shuffle_seed: u32,
}

#[derive(Clone, Copy)]
struct Pick {
    seed: usize,
    why: Match,
    score: f32,
}

/// What one seed offers.
#[derive(Default)]
struct Offer {
    found: HashMap<Uuid, (Match, f32)>,
    /// The seed's own songs, which the list takes only a few of.
    own: Vec<Uuid>,
    sound: bool,
}

impl Offer {
    fn add(&mut self, id: Uuid, why: Match, score: f32) {
        let entry = self.found.entry(id).or_insert((why, score));
        if score > entry.1 {
            *entry = (why, score);
        }
    }
}

/// A stable value from 0 to `SPREAD` for one song and shuffle seed.
fn jitter(shuffle: u32, id: Uuid) -> f32 {
    let (high, low) = id.as_u64_pair();
    let mut x = high ^ low.rotate_left(31) ^ u64::from(shuffle).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 40) as f32 / (1u32 << 24) as f32 * SPREAD
}

fn valid(input: &MixPreviewRequest) -> bool {
    let genre = |value: &String| !value.trim().is_empty() && value.len() <= MAX_GENRE_BYTES;
    let exclude = &input.exclude;
    (1..=MAX_SEEDS).contains(&input.seeds.len())
        && input.seeds.iter().all(|seed| match seed {
            PreviewSeed::Genre { value } => genre(value),
            _ => true,
        })
        && !(input.songs.is_some() && input.minutes.is_some())
        && input.songs.is_none_or(|n| (1..=MAX_SONGS).contains(&n))
        && input.minutes.is_none_or(|n| (1..=MAX_MINUTES).contains(&n))
        && [&exclude.tracks, &exclude.albums, &exclude.artists]
            .iter()
            .all(|ids| ids.len() <= MAX_EXCLUDED)
        && exclude.genres.len() <= 50
        && exclude.genres.iter().all(genre)
}

pub(super) async fn preview(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<MixPreviewRequest>,
) -> Result<Json<MixPreview>, ApiError> {
    if !valid(&input) {
        return Err(invalid());
    }
    let _slot = search_slot()?;
    let user = session.user;
    // Every item seed must be visible before any work starts.
    let mut resolved = Vec::with_capacity(input.seeds.len());
    {
        let mut conn = pool.acquire().await?;
        for seed in &input.seeds {
            let (id, kind) = match seed {
                PreviewSeed::Track { id } => (*id, search::Kind::Track),
                PreviewSeed::Album { id } => (*id, search::Kind::Album),
                PreviewSeed::Artist { id } => (*id, search::Kind::Artist),
                PreviewSeed::Genre { .. } => {
                    resolved.push(None);
                    continue;
                }
            };
            let seed = search::seed(&mut conn, user, id).await?;
            if seed.kind != kind {
                return Err(hidden());
            }
            resolved.push(Some(seed));
        }
    }
    // Collected first: a lazy `map` here does not satisfy the handler's `Send` bound.
    let searches: Vec<_> = resolved
        .iter()
        .map(|seed| sound(&pool, user, seed.as_ref()))
        .collect();
    let sounds: Vec<Option<HashMap<Uuid, f32>>> = stream::iter(searches)
        .buffered(SEARCHES)
        .try_collect()
        .await?;

    // A length in minutes assumes songs of about three and a half minutes for
    // the share of each seed, and takes spare songs to cut from.
    let (target, take) = match input.minutes {
        Some(minutes) => (
            (minutes as usize * 2 / 7).clamp(1, MAX_SONGS),
            (minutes as usize / 2 + 5).min(MAX_SONGS),
        ),
        None => {
            let songs = input.songs.unwrap_or(50);
            (songs, songs)
        }
    };

    let mut tx = snapshot(&pool).await?;
    let mut offers = Vec::with_capacity(input.seeds.len());
    for ((seed, item), sound) in input.seeds.iter().zip(&resolved).zip(sounds) {
        let offer = match (seed, item) {
            (PreviewSeed::Genre { value }, _) => {
                genre_offer(&mut tx, user, value.trim(), target).await?
            }
            (_, Some(item)) => item_offer(&mut tx, user, item, sound, target).await?,
            _ => Offer::default(),
        };
        offers.push(offer);
    }

    let mut ids: Vec<Uuid> = offers
        .iter()
        .flat_map(|offer| offer.found.keys().chain(&offer.own).copied())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut tracks: HashMap<Uuid, mixes::Track> = mixes::tracks(&mut tx, user, &ids)
        .await?
        .into_iter()
        .map(|track| (track.id, track))
        .collect();
    exclude(&mut tx, &input.exclude, &mut tracks).await?;
    let durations: HashMap<Uuid, i64> = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT id, coalesce(duration_ms, 0) FROM entities WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    // The seeds' own songs: a few from each, the rest only to fill a short list.
    let own_cap = (target / (4 * input.seeds.len())).max(1);
    let shuffle = input.shuffle_seed;
    let mut own = HashMap::<Uuid, Pick>::new();
    let mut spare = HashMap::<Uuid, Pick>::new();
    let mut mine = HashSet::new();
    for (index, (offer, seed)) in offers.iter_mut().zip(&input.seeds).enumerate() {
        offer.own.retain(|id| tracks.contains_key(id));
        offer.own.sort_by(|a, b| {
            jitter(shuffle, *b)
                .total_cmp(&jitter(shuffle, *a))
                .then(a.cmp(b))
        });
        let (why, cap) = match seed {
            PreviewSeed::Track { .. } => (Match::Seed, 1),
            PreviewSeed::Album { .. } => (Match::SeedAlbum, own_cap),
            _ => (Match::SeedArtist, own_cap),
        };
        for (place, id) in offer.own.iter().enumerate() {
            mine.insert(*id);
            let pick = Pick {
                seed: index,
                why,
                score: 1.0 + jitter(shuffle, *id),
            };
            if place < cap {
                own.entry(*id).or_insert(pick);
            } else {
                spare.entry(*id).or_insert(pick);
            }
        }
    }
    // Songs of a seed album or artist that sound search also found are still its own.
    let seed_albums: HashSet<Uuid> = input
        .seeds
        .iter()
        .filter_map(|seed| match seed {
            PreviewSeed::Album { id } => Some(*id),
            _ => None,
        })
        .collect();
    let seed_artists: HashSet<Uuid> = input
        .seeds
        .iter()
        .zip(&offers)
        .filter(|(seed, _)| matches!(seed, PreviewSeed::Artist { .. }))
        .flat_map(|(_, offer)| offer.own.iter())
        .filter_map(|id| tracks.get(id).map(|track| track.artist))
        .collect();

    let keep = (target * 2).clamp(*POOL.start(), *POOL.end());
    // A song near several seeds goes to the one that ranks it best, so that a
    // seed with broad matches does not take the others' songs.
    let mut places = HashMap::<Uuid, (usize, Pick)>::new();
    for (index, offer) in offers.iter().enumerate() {
        let mut found: Vec<_> = offer
            .found
            .iter()
            .filter(|(id, _)| {
                !mine.contains(*id)
                    && tracks.get(*id).is_some_and(|track| {
                        !seed_albums.contains(&track.album) && !seed_artists.contains(&track.artist)
                    })
                    // Skits and hour-long mixes break a run. An unknown length passes.
                    && durations
                        .get(*id)
                        .is_some_and(|ms| *ms == 0 || (60_000..=1_200_000).contains(ms))
            })
            .map(|(id, (why, score))| (*id, *why, score + jitter(shuffle, *id)))
            .collect();
        found.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)));
        for (place, (id, why, score)) in found.into_iter().take(keep).enumerate() {
            let pick = Pick {
                seed: index,
                why,
                score,
            };
            let entry = places.entry(id).or_insert((place, pick));
            if place < entry.0 {
                *entry = (place, pick);
            }
        }
    }
    let mut picks: HashMap<Uuid, Pick> = places
        .into_iter()
        .map(|(id, (_, pick))| (id, pick))
        .collect();
    picks.extend(own);

    let mut blocked =
        mixes::blocked_recordings(&mut tx, user, &input.exclude.tracks, false).await?;
    let seeds = input.seeds.len();
    let scored = |picks: &HashMap<Uuid, Pick>| -> Vec<(mixes::Track, f32)> {
        picks
            .iter()
            .filter_map(|(id, pick)| Some((tracks.get(id)?.clone(), pick.score)))
            .collect()
    };
    let mut ranked = scored(&picks);
    let mut order =
        mixes::select_steps(&mut ranked, take, &mut blocked, None, |i, track, score| {
            let turn = picks
                .get(&track.id)
                .is_some_and(|pick| pick.seed == i % seeds);
            score + if turn { TURN } else { 0.0 }
        });
    if order.len() < take {
        spare.retain(|id, _| !picks.contains_key(id));
        let mut rest = scored(&spare);
        let tail = order.last().and_then(|id| tracks.get(id));
        let more = mixes::select_steps(
            &mut rest,
            take - order.len(),
            &mut blocked,
            tail,
            |_, _, score| score,
        );
        order.extend(more);
        picks.extend(spare);
    }
    tx.commit().await?;

    let limit_ms = input.minutes.map(|minutes| i64::from(minutes) * 60_000);
    let mut songs = Vec::new();
    let mut total = 0;
    let mut artists = [None::<Uuid>; 2];
    let mut complete = false;
    for id in order {
        let (Some(track), Some(pick)) = (tracks.get(&id), picks.get(&id)) else {
            continue;
        };
        // The order only repeats an artist when no other is left. Stop at two.
        if artists == [Some(track.artist); 2] {
            continue;
        }
        let duration_ms = durations.get(&id).copied().unwrap_or_default();
        if let Some(limit) = limit_ms {
            // Add the last song only when that lands closer to the length.
            if !songs.is_empty() && total + duration_ms - limit > limit - total {
                complete = true;
                break;
            }
        }
        artists = [artists[1], Some(track.artist)];
        total += duration_ms;
        songs.push(PreviewSong {
            id,
            duration_ms,
            reason: Reason {
                seed: pick.seed,
                r#match: pick.why,
            },
        });
        if limit_ms.map_or(songs.len() >= target, |limit| total >= limit) {
            complete = true;
            break;
        }
    }

    let reports: Vec<_> = offers
        .iter()
        .enumerate()
        .map(|(index, offer)| SeedReport {
            sound: offer.sound,
            songs: songs
                .iter()
                .filter(|song| song.reason.seed == index)
                .count(),
        })
        .collect();
    let analysis = match reports.iter().filter(|report| report.sound).count() {
        0 => Analysis::Metadata,
        n if n == reports.len() => Analysis::Sound,
        _ => Analysis::Partial,
    };
    let ids: Vec<_> = songs.iter().map(|song| song.id).collect();
    let items = song_items(&pool, user, &ids).await?;
    Ok(Json(MixPreview {
        songs,
        items,
        duration_ms: total,
        complete,
        analysis,
        seeds: reports,
        shuffle_seed: shuffle,
    }))
}

/// The songs near one seed in sound, on its own connection so that seeds are
/// searched together. A seed without analysis has none.
async fn sound(
    pool: &PgPool,
    user: Uuid,
    seed: Option<&search::Seed>,
) -> Result<Option<HashMap<Uuid, f32>>, ApiError> {
    let Some(seed) = seed else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await?;
    let Some(center) = search::seed_center(&mut conn, seed).await? else {
        return Ok(None);
    };
    let (scores, _) = mixes::neighbor_scores(&mut conn, user, Some(&center), &[]).await?;
    Ok(Some(scores))
}

/// A track, album or artist seed. Sound leads. Artist, credits and genres
/// stand in when the seed has no analysis or too little is near it.
async fn item_offer(
    conn: &mut PgConnection,
    user: Uuid,
    seed: &search::Seed,
    sound: Option<HashMap<Uuid, f32>>,
    target: usize,
) -> Result<Offer, ApiError> {
    let own = match seed.kind {
        search::Kind::Track => vec![seed.id],
        kind => item_tracks(conn, seed.id, kind).await?,
    };
    let mut offer = Offer {
        sound: sound.is_some(),
        own,
        ..Offer::default()
    };
    for (id, similarity) in sound.into_iter().flatten() {
        offer.add(id, Match::Sound, similarity);
    }
    if offer.sound && offer.found.len() >= target * 2 {
        return Ok(offer);
    }

    let artist: Uuid = sqlx::query_scalar(
        "SELECT CASE i.kind WHEN 'artist' THEN i.id WHEN 'album' THEN i.parent_id ELSE a.parent_id END
         FROM entities i LEFT JOIN entities a ON a.id = i.parent_id WHERE i.id = $1",
    )
    .bind(seed.id)
    .fetch_one(&mut *conn)
    .await?;
    if seed.kind != search::Kind::Artist {
        for id in item_tracks(conn, artist, search::Kind::Artist).await? {
            offer.add(id, Match::SameArtist, 0.55);
        }
    }
    for related in related_artists(conn, artist).await? {
        for id in item_tracks(conn, related, search::Kind::Artist).await? {
            offer.add(id, Match::RelatedArtist, 0.5);
        }
    }

    let mut sources = item_tracks(conn, seed.id, seed.kind).await?;
    sources.truncate(32);
    let sources = mixes::tracks(conn, user, &sources).await?;
    let mut counts = BTreeMap::<String, (usize, String)>::new();
    for (_, _, name) in labels(conn, &sources, Some(MusicLabelKind::Genre)).await? {
        counts.entry(label_key(&name)).or_insert((0, name)).0 += 1;
    }
    let mut genres: Vec<_> = counts.into_iter().collect();
    genres.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let mut shared = HashMap::<Uuid, u8>::new();
    for (key, (_, name)) in genres.into_iter().take(3) {
        let mut ids = genre_tracks(conn, user, &key, GENRE_MATCHES).await?;
        if name != key {
            ids.extend(genre_tracks(conn, user, &name, GENRE_MATCHES).await?);
            ids.sort_unstable();
            ids.dedup();
        }
        for id in ids {
            *shared.entry(id).or_default() += 1;
        }
    }
    for (id, genres) in shared {
        offer.add(id, Match::Genre, 0.2 + 0.1 * f32::from(genres));
    }
    Ok(offer)
}

/// Artists who share a performer or feature credit with `artist`, most often first.
async fn related_artists(conn: &mut PgConnection, artist: Uuid) -> Result<Vec<Uuid>, ApiError> {
    Ok(sqlx::query_scalar(
        "WITH mine AS MATERIALIZED (
             SELECT t.id FROM entities a JOIN entities t ON t.parent_id = a.id AND t.kind = 'track'
             WHERE a.parent_id = $1 AND a.kind = 'album' AND a.available AND t.available
             ORDER BY t.id LIMIT 256
         ), credited AS MATERIALIZED (
             SELECT entity_id FROM (
                 (SELECT entity_id FROM music_contributors
                  WHERE artist_id = $1 AND role IN ('performer','featured','remixer') LIMIT 128)
                 UNION ALL
                 (SELECT entity_id FROM music_credits WHERE artist_id = $1 LIMIT 128)
             ) c
         ), related AS (
             SELECT c.artist_id AS id FROM mine JOIN music_contributors c ON c.entity_id = mine.id
             WHERE c.role IN ('performer','featured','remixer')
             UNION ALL
             SELECT c.artist_id FROM mine JOIN music_credits c ON c.entity_id = mine.id
             UNION ALL
             SELECT a.parent_id FROM credited c
             JOIN entities t ON t.id = c.entity_id AND t.kind = 'track'
             JOIN entities a ON a.id = t.parent_id
         )
         SELECT id FROM related WHERE id IS NOT NULL AND id <> $1
         GROUP BY id ORDER BY count(*) DESC, id LIMIT 8",
    )
    .bind(artist)
    .fetch_all(conn)
    .await?)
}

/// A genre seed: songs with the genre, then songs that sound like them.
async fn genre_offer(
    conn: &mut PgConnection,
    user: Uuid,
    value: &str,
    target: usize,
) -> Result<Offer, ApiError> {
    let key = label_key(value);
    let mut ids = genre_tracks(conn, user, &key, GENRE_MATCHES).await?;
    if value != key {
        ids.extend(genre_tracks(conn, user, value, GENRE_MATCHES).await?);
    }
    ids.sort_unstable();
    ids.dedup();
    // The genre index holds catalog genres. File tags need a look at each song.
    if ids.len() < FEW_IN_GENRE {
        let mut sampled = sample(conn, user, "track", 24, false).await?;
        sampled.sort_unstable();
        let sampled = mixes::tracks(conn, user, &sampled).await?;
        ids.extend(
            labels(conn, &sampled, Some(MusicLabelKind::Genre))
                .await?
                .into_iter()
                .filter_map(|(id, _, name)| (label_key(&name) == key).then_some(id)),
        );
        ids.sort_unstable();
        ids.dedup();
    }
    let mut tracks = mixes::tracks(conn, user, &ids).await?;
    tracks.sort_by_key(|track| track.id);
    // Spread the sample that stands for the genre's sound across its songs.
    let step = (tracks.len() / 48).max(1);
    let files: Vec<_> = tracks
        .iter()
        .step_by(step)
        .take(48)
        .map(|track| track.file_id)
        .collect();
    let center = search::center(
        mixes::embeddings(conn, &files)
            .await?
            .into_iter()
            .map(|(_, vector)| (vector, 1.0)),
    );
    let mut offer = Offer {
        sound: center.is_some(),
        ..Offer::default()
    };
    for track in &tracks {
        offer.add(track.id, Match::Genre, 0.75);
    }
    if offer.found.len() < target * 2 {
        let (scores, _) = mixes::neighbor_scores(conn, user, center.as_deref(), &[]).await?;
        for (id, similarity) in scores {
            offer.add(id, Match::Sound, similarity * 0.6);
        }
    }
    Ok(offer)
}

/// Remove the songs, albums, artists and genres that the request leaves out.
async fn exclude(
    conn: &mut PgConnection,
    exclude: &Exclude,
    tracks: &mut HashMap<Uuid, mixes::Track>,
) -> Result<(), ApiError> {
    let songs: HashSet<_> = exclude.tracks.iter().copied().collect();
    let albums: HashSet<_> = exclude.albums.iter().copied().collect();
    let mut artists: HashSet<_> = exclude.artists.iter().copied().collect();
    if !artists.is_empty() {
        // A matched artist is known by its MusicBrainz ID in every library.
        artists.extend(
            sqlx::query_scalar::<_, Uuid>(
                "SELECT value::uuid FROM entities_details
                 WHERE entity_id = ANY($1) AND key = 'musicbrainz' AND ordinal = 0
                   AND value ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
                   AND value <> '00000000-0000-0000-0000-000000000000'",
            )
            .bind(&exclude.artists)
            .fetch_all(&mut *conn)
            .await?,
        );
    }
    tracks.retain(|id, track| {
        !songs.contains(id) && !albums.contains(&track.album) && !artists.contains(&track.artist)
    });
    let genres: HashSet<_> = exclude.genres.iter().map(|name| label_key(name)).collect();
    if !genres.is_empty() {
        let candidates: Vec<&mixes::Track> = tracks.values().collect();
        let dropped: HashSet<Uuid> = labels(conn, &candidates, Some(MusicLabelKind::Genre))
            .await?
            .into_iter()
            .filter_map(|(id, _, name)| genres.contains(&label_key(&name)).then_some(id))
            .collect();
        tracks.retain(|id, _| !dropped.contains(id));
    }
    Ok(())
}
