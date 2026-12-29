use std::collections::{HashMap, HashSet};

use rand_core::{OsRng, RngCore};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    ApiError,
    flow::Flow,
    made::{self, Made, MixKind},
    reasons::{self, Heard, Reason},
    same_song::{Song, Songs, nobody, performers},
    search,
};
use crate::http::say::Say;

const RECENT_SAMPLES: i64 = 256;
const TASTE_SAMPLES: usize = 32;
const REDISCOVER_DAYS: f32 = 30.0;
const DEEP_CUT_MAX_PLAYS: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mix {
    Daily,
    Favorites,
    Rediscover,
    Discovery,
    Radio,
    /// A mix from the list, named by `mix_id`.
    Made,
}

impl Mix {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Favorites => "favorites",
            Self::Rediscover => "rediscover",
            Self::Discovery => "discovery",
            Self::Radio => "radio",
            Self::Made => "made",
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct MixOption {
    /// Stable while the mix lasts.
    id: String,
    /// The `mix` value of its queue. `made` also takes `mix_id`.
    mix: Mix,
    kind: MixKind,
    title: String,
    /// Why the mix is there.
    description: String,
    /// The title and the description for other languages. Null when there is no
    /// value inside, and for a mix that was made before they were kept.
    title_say: Option<Say>,
    description_say: Option<Say>,
    available: bool,
    /// Songs in a made mix.
    songs: Option<usize>,
    /// When a new selection replaces it.
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Up to four distinct album covers, ordered by strength of the mix's seed evidence.
    covers: Vec<MixCover>,
    /// An artist of the mix with a picture: the strongest seed, or for a mix
    /// about no one artist, the one with most of its songs. Within one answer
    /// an artist is named twice only when no other is left.
    artist: Option<MixArtist>,
    /// A new set of the account is being drawn. Read the list again shortly.
    pub(super) drawing: bool,
    /// The albums behind the mix, the strongest first, one entry for each song.
    #[serde(skip)]
    seeds: Vec<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MixArtist {
    item_id: Uuid,
    title: String,
    /// The picture to ask the item for.
    role: ArtistRole,
}

#[derive(Serialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum ArtistRole {
    Portrait,
    Backdrop,
}

#[derive(Serialize, JsonSchema)]
struct MixCover {
    id: Uuid,
    role: CoverRole,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CoverRole {
    Cover,
}

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Track {
    pub(super) id: Uuid,
    pub(super) album: Uuid,
    /// The main performer. On a compilation that is not the artist of the
    /// album, and a song whose performer is not known is by nobody else.
    pub(super) artist: Uuid,
    title: String,
    performers: Vec<String>,
    /// The artist of the album. None on a compilation of several.
    owner: Option<String>,
    /// Filled from the three above once, for all comparisons.
    #[sqlx(skip)]
    pub(super) song: Song,
    /// On an album of its performer, not on a compilation.
    own_album: bool,
    lossless: bool,
    duration_ms: i64,
    pub(super) file_id: Uuid,
    stamp: String,
    recording: Option<String>,
    fingerprint: Option<Vec<u8>>,
    age: Option<f32>,
    pub(super) play_count: i32,
    finished: bool,
    loved: bool,
    liked: bool,
    /// Its album or artist has a thumbs up.
    backed: bool,
}

/// Copies of one mix whose lengths differ by less are both whole.
const EXCERPT_MS: i64 = 10_000;

impl Track {
    /// Whether this copy of a song is the better one: the whole song before an
    /// excerpt of a continuous mix, then the better file, then the album of
    /// the performer.
    fn better_than(&self, other: &Self) -> bool {
        let longer = self.duration_ms - other.duration_ms;
        if longer.abs() > EXCERPT_MS && self.duration_ms > 0 && other.duration_ms > 0 {
            return longer > 0;
        }
        (self.lossless, self.own_album) > (other.lossless, other.own_album)
    }

    fn positive(&self) -> bool {
        self.loved || self.liked || self.backed
    }

    pub(super) fn feedback(&self) -> f32 {
        // One thumb on an album or artist is spread over many songs.
        f32::from(self.loved) * 1.5 + f32::from(self.liked) + f32::from(self.backed) * 0.5
    }

    pub(super) fn heard(&self) -> Heard {
        Heard {
            loved: self.loved,
            liked: self.liked,
            backed: self.backed,
            plays: self.play_count,
            age: self.age,
        }
    }

    fn taste(&self) -> f32 {
        let recency = self.age.map_or(0.0, |days| 1.0 / (1.0 + days / 30.0));
        self.feedback() + recency + f32::from(self.finished) * recency * 0.5
    }
}

// Each candidate and its album and artist are looked up by ID. As plain joins
// the thumbs-down filter makes the planner read every song first.
macro_rules! tracks_with {
    ($candidates:expr, $version:literal) => {
        concat!($candidates, "
     SELECT i.id, a.id AS album,
        CASE WHEN by.own_album THEN owner.id
             ELSE coalesce(first.mbid, first.artist_id, md5(first.folded)::uuid, i.id) END AS artist,
        i.title, coalesce(by.names, '{}') AS performers,
        CASE WHEN NOT by.nobody THEN r.title END AS owner,
        by.own_album, coalesce(i.lossless, false) AS lossless,
        coalesce(i.duration_ms, 0) AS duration_ms,
        active.file_id, active.stamp,
        nullif(lower(recording.value), '00000000-0000-0000-0000-000000000000') AS recording,
        sha256(nullif(sp.fingerprint, ''::bytea)) AS fingerprint,
        CASE WHEN p.last_played_at IS NOT NULL THEN
            (extract(epoch FROM greatest(now() - p.last_played_at, interval '0')) / 86400)::real END AS age,
        coalesce(p.play_count, 0) AS play_count,
        coalesce(p.finished, false) AS finished,
        coalesce(reaction.loved, false) AS loved,
        coalesce(reaction.liked, false) AS liked,
        i.id IN ", marked!("liked"), " AS backed
     FROM candidates c
     CROSS JOIN LATERAL (SELECT * FROM entities WHERE id = c.id OFFSET 0) i
     CROSS JOIN LATERAL (SELECT * FROM entities WHERE id = i.parent_id OFFSET 0) a
     CROSS JOIN LATERAL (SELECT * FROM entities WHERE id = a.parent_id OFFSET 0) r
     JOIN library_access g ON g.library_id = i.library_id AND g.account_id = $1
     JOIN libraries l ON l.id = i.library_id AND l.kind = 'music' AND l.removed_at IS NULL
     -- The matched ID comes last and wins over the file's tag.
     LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id = r.id
         AND key = 'musicbrainz' ORDER BY ordinal DESC LIMIT 1) artist ON true
     LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id = i.id
         AND key = 'musicbrainz' ORDER BY ordinal DESC LIMIT 1) recording ON true
     CROSS JOIN LATERAL (SELECT
         CASE WHEN artist.value ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
              AND artist.value <> '00000000-0000-0000-0000-000000000000'
              THEN artist.value::uuid ELSE r.id END AS id) owner
     -- Who performs it, the main one first. An ID of the credit, or of the
     -- artist that it links to, is the same on every album.
     LEFT JOIN LATERAL (
         SELECT c.folded, c.artist_id, coalesce(c.mbid, (
             SELECT d.value::uuid FROM entity_fields d
             WHERE d.field_type='detail' AND d.entity_id = c.artist_id AND d.key = 'musicbrainz'
               AND d.value ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
             ORDER BY d.ordinal DESC LIMIT 1)) AS mbid
         FROM (
             SELECT 1 AS source, n, folded, artist_id, mbid FROM credit_entries
             WHERE entry_type='person' AND entity_id = i.id AND role = 'performer'
             UNION ALL
             SELECT 2, m.position, lower(btrim(e.title)), m.artist_id, NULL
             FROM item_credits m JOIN entities e ON e.id = m.artist_id
             WHERE m.credit_type='artist' AND m.entity_id = i.id AND m.role = 'performer'
         ) c WHERE c.folded NOT IN ('various artists', 'various', '[unknown]')
         ORDER BY c.source, c.n, c.folded LIMIT 1
     ) first ON true
     CROSS JOIN LATERAL (SELECT ", performers!("i.id"), " AS names) named
     -- An album of somebody who mixed the songs of others is a compilation too.
     CROSS JOIN LATERAL (SELECT ", nobody!("r", "artist.value"), " AS nobody) va
     CROSS JOIN LATERAL (SELECT named.names, va.nobody, NOT va.nobody
         AND (named.names IS NULL OR lower(btrim(r.title)) = ANY(named.names)
              OR coalesce(first.artist_id = r.id, false)
              OR coalesce(first.mbid = owner.id, false)) AS own_album) by
     LEFT JOIN account_items p ON p.account_id = $1 AND p.entity_id = i.id AND p.position_unit = 'ms'
     CROSS JOIN LATERAL (
         SELECT f.id AS file_id, f.content_stamp AS stamp FROM entity_files s
         JOIN library_files f ON f.id = s.file_id
         JOIN library_paths root ON root.id = f.library_path_id AND root.library_id = i.library_id
         WHERE s.entity_id = i.id AND f.class = 'primary' AND f.status = 'ok'
           AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
           AND EXISTS (SELECT FROM file_streams a WHERE a.file_id = f.id AND a.kind = 'audio')
         ORDER BY s.part_number, f.id LIMIT 1
     ) active
     CROSS JOIN LATERAL (
         SELECT bool_or(l.type = 'loved') AS loved, bool_or(l.type = 'liked') AS liked,
                bool_or(l.type = 'disliked') AS disliked
         FROM lists l JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id = l.id AND li.entity_id = i.id
         WHERE l.account_id = $1 AND l.type IN ('loved', 'liked', 'disliked')
     ) reaction
     LEFT JOIN sonic_analysis sp ON sp.file_id = active.file_id AND sp.embedding IS NOT NULL
     WHERE i.available AND i.kind = 'track'
       AND a.library_id = i.library_id AND a.available AND a.kind = 'album'
       AND r.library_id = i.library_id AND r.available AND r.kind = 'artist'
       AND NOT coalesce(reaction.disliked, false)
       AND i.id NOT IN ", marked!("disliked"))
    };
}

fn known(mut tracks: Vec<Track>) -> Vec<Track> {
    for track in &mut tracks {
        track.song = Song::new(&track.title, &track.performers, track.owner.as_deref());
    }
    tracks
}

async fn evidence(conn: &mut PgConnection, user: Uuid, mix: Mix) -> Result<Vec<Track>, ApiError> {
    let query = tracks_with!(
        concat!("WITH played AS MATERIALIZED (
             SELECT p.entity_id AS id FROM account_items p
             JOIN entities i ON i.id = p.entity_id AND i.available AND i.kind = 'track'
             JOIN library_access g ON g.library_id = i.library_id AND g.account_id = p.account_id
             WHERE p.account_id = $1 AND p.position_unit = 'ms' AND p.last_played_at IS NOT NULL
                 AND ($2 <> 'rediscover' OR p.last_played_at < now() - interval '30 days')
                 AND $2 <> 'favorites'
                 AND p.entity_id NOT IN (
                     SELECT entity_id FROM unlearned_songs WHERE account_id = $1)
             ORDER BY p.last_played_at DESC, p.entity_id DESC LIMIT $3
         ), positive AS MATERIALIZED (
             SELECT e.entity_id AS id FROM (VALUES ('loved'), ('liked')) f(kind)
             CROSS JOIN LATERAL (
                 SELECT li.entity_id FROM lists l JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id = l.id
                 JOIN entities i ON i.id = li.entity_id AND i.available AND i.kind = 'track'
                 JOIN library_access g ON g.library_id = i.library_id AND g.account_id = l.account_id
                 WHERE l.account_id = $1 AND l.type = f.kind AND $2 <> 'rediscover'
                 ORDER BY li.id DESC LIMIT $3
             ) e
             UNION (
                 SELECT t.id FROM entities t WHERE t.kind = 'track' AND t.available
                     AND $2 <> 'rediscover' AND t.id IN ", marked!("liked"), "
                 ORDER BY t.id DESC LIMIT $3
             )
         ), candidates AS (SELECT id FROM played UNION SELECT id FROM positive)"), "$4"
    );
    Ok(known(
        sqlx::query_as(query)
            .bind(user)
            .bind(mix.id())
            .bind(RECENT_SAMPLES)
            .fetch_all(conn)
            .await?,
    ))
}

pub(super) async fn tracks(
    conn: &mut PgConnection,
    user: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Track>, ApiError> {
    let query = tracks_with!("WITH candidates AS (SELECT unnest($2::uuid[]) AS id)", "$3");
    Ok(known(
        sqlx::query_as(query)
            .bind(user)
            .bind(ids)
            .fetch_all(conn)
            .await?,
    ))
}

fn taste_files(evidence: &[Track]) -> HashMap<Uuid, f32> {
    let mut ranked: Vec<_> = evidence.iter().collect();
    ranked.sort_by(|a, b| b.taste().total_cmp(&a.taste()).then(a.id.cmp(&b.id)));
    let mut by_artist = HashMap::new();
    let mut stamps = HashSet::new();
    let mut files = HashMap::new();
    for track in ranked {
        let count = by_artist.entry(track.artist).or_insert(0);
        if *count < 4 && stamps.insert(track.stamp.as_str()) {
            *count += 1;
            files.insert(track.file_id, track.taste().max(0.25));
            if files.len() == TASTE_SAMPLES {
                break;
            }
        }
    }
    files
}

pub(super) async fn embeddings(
    conn: &mut PgConnection,
    files: &[Uuid],
) -> Result<Vec<(Uuid, Vec<f32>)>, ApiError> {
    Ok(sqlx::query_as(
        "SELECT file_id, embedding FROM sonic_analysis
         WHERE file_id = ANY($1) AND embedding IS NOT NULL ORDER BY file_id",
    )
    .bind(files)
    .fetch_all(conn)
    .await?)
}

/// Release years, from the album when the track has none.
pub(super) async fn years(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, i32>, ApiError> {
    Ok(sqlx::query_as::<_, (Uuid, i32)>(
        "SELECT t.id, coalesce(t.year, a.year) FROM unnest($1::uuid[]) x(id)
         JOIN entities t ON t.id = x.id JOIN entities a ON a.id = t.parent_id
         WHERE coalesce(t.year, a.year) BETWEEN 1000 AND 9999",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect())
}

async fn taste_center(
    conn: &mut PgConnection,
    evidence: &[Track],
) -> Result<Option<Vec<f32>>, ApiError> {
    let files = taste_files(evidence);
    if files.is_empty() {
        return Ok(None);
    }
    let profiles = embeddings(conn, &files.keys().copied().collect::<Vec<_>>()).await?;
    Ok(search::center(
        profiles
            .into_iter()
            .map(|(file_id, vector)| (vector, files[&file_id])),
    ))
}

/// Why each of these songs is in a ranked mix, in their order.
pub(super) async fn reasons(
    conn: &mut PgConnection,
    user: Uuid,
    mix: Mix,
    songs: &[Uuid],
) -> Result<Vec<Option<Reason>>, ApiError> {
    let now = chrono::Utc::now();
    let tracks: HashMap<Uuid, Track> = tracks(conn, user, songs)
        .await?
        .into_iter()
        .map(|track| (track.id, track))
        .collect();
    let mut why: HashMap<Uuid, Reason> = tracks
        .values()
        .filter_map(|track| {
            let reason = match (track.heard().reason(now), track.age) {
                (reason, Some(days)) if mix == Mix::Rediscover => reason
                    .filter(|reason| reason.code != "song_played_often")
                    .unwrap_or_else(|| reasons::long_ago(days, now)),
                (Some(reason), _) => reason,
                (None, Some(_)) => Reason::plain("song_played"),
                (None, None) => return None,
            };
            Some((track.id, reason))
        })
        .collect();
    // The others are there for their sound. Name the song they come from.
    let near: Vec<&Track> = tracks
        .values()
        .filter(|track| !why.contains_key(&track.id))
        .collect();
    if !near.is_empty() {
        let evidence = evidence(conn, user, mix).await?;
        let taste = taste_files(&evidence);
        let known: Vec<&Track> = evidence
            .iter()
            .filter(|track| taste.contains_key(&track.file_id))
            .collect();
        let files: Vec<Uuid> = near.iter().map(|track| track.file_id).collect();
        let closest = reasons::closest(conn, &files, &known).await?;
        let ids: Vec<Uuid> = closest.values().copied().collect();
        let names = reasons::names(conn, &ids).await?;
        for track in near {
            if let Some((song, artist)) = closest
                .get(&track.file_id)
                .and_then(|known| names.get(known))
            {
                let about = vec![song.clone(), artist.clone()];
                let code = "song_like";
                why.insert(track.id, Reason { code, about });
            }
        }
    }
    Ok(songs.iter().map(|id| why.remove(id)).collect())
}

/// Seed tracks in the order in which they speak for a mix.
fn strongest_first(mut source: Vec<&Track>, mix: Mix) -> Vec<&Track> {
    let score = |track: &Track| match mix {
        Mix::Rediscover => {
            track.feedback() + (track.age.unwrap_or_default() / REDISCOVER_DAYS).min(4.0)
        }
        _ => track.taste(),
    };
    source.sort_by(|a, b| score(b).total_cmp(&score(a)).then(a.id.cmp(&b.id)));
    source
}

pub(super) async fn options(
    conn: &mut PgConnection,
    user: Uuid,
) -> Result<Vec<MixOption>, ApiError> {
    let signals = evidence(conn, user, Mix::Daily).await?;
    let favorites = signals.iter().any(Track::positive);
    let rediscover = evidence(conn, user, Mix::Rediscover).await?;
    let artwork = albums_with_covers(conn, signals.iter().chain(&rediscover)).await?;
    let source = |id| -> Vec<&Track> {
        match id {
            Mix::Favorites => signals.iter().filter(|track| track.positive()).collect(),
            Mix::Rediscover => rediscover.iter().collect(),
            _ => signals.iter().collect(),
        }
    };
    let covers = |source: Vec<&Track>, id| {
        let source = strongest_first(source, id);
        let mut seen = HashSet::new();
        source
            .into_iter()
            .filter(|track| artwork.contains(&track.album) && seen.insert(track.album))
            .take(4)
            .map(|track| MixCover {
                id: track.album,
                role: CoverRole::Cover,
            })
            .collect()
    };
    let files: Vec<_> = taste_files(&signals).into_keys().collect();
    let discovery = !files.is_empty()
        && sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM sonic_analysis
                            WHERE file_id = ANY($1) AND embedding IS NOT NULL)",
        )
        .bind(files)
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
            "Loved mix",
            "Tracks you love or gave a thumbs up, also by their album or artist.",
            favorites,
        ),
        (
            Mix::Rediscover,
            "Rediscover",
            "Return to tracks you played at least 30 days ago.",
            !rediscover.is_empty(),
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
        id: id.id().to_owned(),
        mix: id,
        kind: match id {
            Mix::Favorites => MixKind::Favorites,
            Mix::Rediscover => MixKind::Rediscover,
            Mix::Discovery => MixKind::Discovery,
            _ => MixKind::Daily,
        },
        title: title.to_owned(),
        description: description.to_owned(),
        title_say: None,
        description_say: None,
        available,
        songs: None,
        expires_at: None,
        covers: if available {
            covers(source(id), id)
        } else {
            Vec::new()
        },
        artist: None,
        drawing: false,
        seeds: if available {
            strongest_first(source(id), id)
                .iter()
                .map(|track| track.album)
                .collect()
        } else {
            Vec::new()
        },
    })
    .collect())
}

async fn albums_with_covers<'a>(
    conn: &mut PgConnection,
    tracks: impl Iterator<Item = &'a Track>,
) -> Result<HashSet<Uuid>, ApiError> {
    let (albums, files): (Vec<_>, Vec<_>) =
        tracks.map(|track| (track.album, track.file_id)).unzip();
    let ids = sqlx::query_scalar(
        "SELECT DISTINCT x.album FROM unnest($1::uuid[], $2::uuid[]) x(album, file_id)
         -- OFFSET 0 looks each file up by its ID instead of reading every file.
         CROSS JOIN LATERAL (SELECT id, path, library_path_id FROM library_files
             WHERE id = x.file_id OFFSET 0) f
         CROSS JOIN LATERAL (SELECT regexp_replace(f.path, '[^/]*$', '') AS dir) p
         WHERE EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id = x.album
                       AND d.key IN ('artwork_cover', 'artwork_poster', 'artwork_portrait') AND d.value <> '')
            OR EXISTS (SELECT FROM file_stream_facts d WHERE d.file_id = f.id
                       AND d.attached_pic = 'true')
            OR (p.dir <> '' AND EXISTS (
                SELECT FROM library_files art WHERE art.library_path_id = f.library_path_id
                   AND art.class = 'artwork' AND art.status = 'ok'
                   AND art.path >= p.dir AND art.path < left(p.dir, length(p.dir) - 1) || '0'
                   AND substring(art.path FROM length(p.dir) + 1) ~* '^(cover|folder|poster|primary)\\.(jpg|jpeg|png|webp)$'
            ))",
    ).bind(albums).bind(files).fetch_all(conn).await?;
    Ok(ids.into_iter().collect())
}

/// The made mixes as entries of the list, without songs that have since
/// left the account's reach or got a thumbs down.
pub(super) async fn made_options(
    conn: &mut PgConnection,
    user: Uuid,
    made: Vec<Made>,
) -> Result<Vec<MixOption>, ApiError> {
    let playable = made::playable(conn, user, &made).await?;
    let artwork = albums_with_covers(conn, playable.values()).await?;
    Ok(made
        .into_iter()
        .filter_map(|mix| {
            let songs: Vec<_> = mix.songs.iter().filter_map(|id| playable.get(id)).collect();
            if songs.len() < made::MIN_SHOWN {
                return None;
            }
            let mut seen = HashSet::new();
            let covers = songs
                .iter()
                .filter(|track| artwork.contains(&track.album) && seen.insert(track.album))
                .take(4)
                .map(|track| MixCover {
                    id: track.album,
                    role: CoverRole::Cover,
                })
                .collect();
            let (title_say, description_say) =
                made::said(mix.kind, mix.about.as_deref(), mix.personal);
            Some(MixOption {
                id: mix.id,
                mix: Mix::Made,
                kind: mix.kind,
                title: mix.title,
                description: mix.description,
                title_say,
                description_say,
                available: true,
                songs: Some(songs.len()),
                expires_at: Some(mix.expires_at),
                covers,
                artist: None,
                drawing: false,
                seeds: songs.iter().map(|track| track.album).collect(),
            })
        })
        .collect())
}

/// An artist with a picture: ID, name, whether to ask for the portrait, and
/// whether the picture is large enough to fill a cover.
type Pictured = (Uuid, String, bool, bool);

/// Name an artist with a picture for each mix, all from one statement.
pub(super) async fn pictured(
    conn: &mut PgConnection,
    user: Uuid,
    options: &mut [MixOption],
) -> Result<(), ApiError> {
    let albums: Vec<Uuid> = options
        .iter()
        .flat_map(|option| option.seeds.iter().copied())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let artists: HashMap<Uuid, Pictured> =
        sqlx::query_as::<_, (Uuid, Uuid, String, bool, bool)>(concat!(
            // A picture whose address names a size under 500 pixels looks
            // empty on a cover, so it counts as the last resort.
            "SELECT al.id,r.id,r.display_title,
                    picture.portrait OR NOT picture.backdrop,
                    picture.portrait OR picture.backdrop
             FROM unnest($2::uuid[]) x(id)
             JOIN entities al ON al.id=x.id AND al.kind='album' AND al.available
             JOIN entities r ON r.id=al.parent_id AND r.kind='artist' AND r.available
             JOIN library_access g ON g.library_id=r.library_id AND g.account_id=$1
             JOIN libraries l ON l.id=r.library_id AND l.removed_at IS NULL
             CROSS JOIN LATERAL (
                 SELECT coalesce(bool_or(d.key<>'artwork_backdrop'
                            AND d.value !~ '/[hw]:([1-9][0-9]?|[1-4][0-9]{2})/'
                            AND d.value !~ '/([1-9][0-9]?|[1-4][0-9]{2})x([1-9][0-9]?|[1-4][0-9]{2})[./_-]'),false)
                            AS portrait,
                        coalesce(bool_or(d.key='artwork_backdrop'),false) AS backdrop,
                        count(*) AS stored
                 FROM entity_fields d
                 WHERE d.field_type='detail' AND d.entity_id=r.id AND d.value<>'' AND d.key IN
                     ('artwork_portrait','artwork_poster','artwork_cover','artwork_backdrop')
             ) picture
             WHERE picture.stored>0",
            crate::rights::age_open!("r", "$1")
        ))
        .bind(user)
        .bind(albums)
        .fetch_all(conn)
        .await?
        .into_iter()
        .map(|(album, id, title, portrait, large)| (album, (id, title, portrait, large)))
        .collect();
    let mut named = HashSet::new();
    for option in options {
        // Each artist once, with the number of the mix's songs, strongest first.
        let mut found: Vec<(&Pictured, usize)> = Vec::new();
        let mut at = HashMap::new();
        for artist in option.seeds.iter().filter_map(|album| artists.get(album)) {
            let place = *at.entry(artist.0).or_insert_with(|| {
                found.push((artist, 0));
                found.len() - 1
            });
            found[place].1 += 1;
        }
        if matches!(
            option.kind,
            MixKind::Daily
                | MixKind::Discovery
                | MixKind::Genre
                | MixKind::Mood
                | MixKind::Decade
                | MixKind::Artist
        ) {
            // A stable sort: of equals the stronger seed stays first.
            found.sort_by_key(|(_, songs)| std::cmp::Reverse(*songs));
        }
        // Copies of an artist in two libraries are one artist here.
        // A large picture before a small one, and then a new artist before one
        // that another mix shows.
        let chosen = found
            .iter()
            .min_by_key(|(artist, _)| (!artist.3, named.contains(&artist.1.to_lowercase())));
        option.artist = chosen.map(|((id, title, portrait, _), _)| {
            named.insert(title.to_lowercase());
            MixArtist {
                item_id: *id,
                title: title.clone(),
                role: if *portrait {
                    ArtistRole::Portrait
                } else {
                    ArtistRole::Backdrop
                },
            }
        });
    }
    Ok(())
}

/// The kind, title and description of a ranked mix, if it has songs to offer.
pub(super) async fn named(
    conn: &mut PgConnection,
    user: Uuid,
    mix: Mix,
) -> Result<Option<(String, String, String)>, ApiError> {
    let options = options(conn, user).await?;
    let Some(option) = options
        .into_iter()
        .find(|option| option.id == mix.id() && option.available)
    else {
        return Ok(None);
    };
    let kind =
        serde_json::to_value(option.kind).map_err(|error| sqlx::Error::Encode(error.into()))?;
    Ok(Some((
        kind.as_str().unwrap_or_default().to_string(),
        option.title,
        option.description,
    )))
}

/// The artist pictured for one mix, from the albums of its songs.
pub(super) async fn artist_of(
    conn: &mut PgConnection,
    user: Uuid,
    kind: MixKind,
    seeds: Vec<Uuid>,
) -> Result<Option<MixArtist>, ApiError> {
    let mut option = [MixOption {
        id: String::new(),
        mix: Mix::Made,
        kind,
        title: String::new(),
        description: String::new(),
        title_say: None,
        description_say: None,
        available: true,
        songs: None,
        expires_at: None,
        covers: Vec::new(),
        artist: None,
        drawing: false,
        seeds,
    }];
    pictured(conn, user, &mut option).await?;
    let [option] = option;
    Ok(option.artist)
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
    if mix != Mix::Radio {
        return listed(conn, ranked, limit, blocked).await;
    }
    let ids = select(ranked, limit, blocked, None);
    let first = seed.filter(|seed| seed.kind == search::Kind::Track);
    super::flow::ordered(conn, user, first.map(|seed| seed.id), ids).await
}

/// The songs of a list that stays: chosen by taste, in an order that a player
/// can mix.
pub(super) async fn listed(
    conn: &mut PgConnection,
    mut ranked: Vec<(Track, f32)>,
    size: usize,
    mut blocked: Recordings,
) -> Result<Vec<Uuid>, ApiError> {
    let flow = Flow::of(conn, ranked.iter().map(|(track, _)| track)).await?;
    let more = super::flow::candidates(size);
    let ids = select_steps(&mut ranked, more, &mut blocked, None, |_, _, score| score);
    Ok(flow.order(None, flow.choose(ids, size)))
}

/// One radio from several seeds. The seeds take turns, so each part of a
/// varied playlist gets its songs. An average would match none of them.
pub(super) async fn shared_radio(
    conn: &mut PgConnection,
    user: Uuid,
    seeds: &[search::Seed],
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    radio_from(conn, user, seeds, limit, None).await
}

/// Start on the fact, then let its examples take turns as radio seeds.
pub(super) async fn fact_radio(
    conn: &mut PgConnection,
    user: Uuid,
    seeds: &[search::Seed],
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let Some(first) = seeds.first().filter(|_| limit > 0) else {
        return Ok(Vec::new());
    };
    let mut songs = vec![first.id];
    if limit > 1 {
        songs.extend(radio_from(conn, user, seeds, limit - 1, Some(first.id)).await?);
    }
    Ok(songs)
}

async fn radio_from(
    conn: &mut PgConnection,
    user: Uuid,
    seeds: &[search::Seed],
    limit: usize,
    after: Option<Uuid>,
) -> Result<Vec<Uuid>, ApiError> {
    let mut places = HashMap::<Uuid, (Track, usize)>::new();
    for seed in seeds {
        let (mut ranked, _) = rank(conn, user, Mix::Radio, Some(seed)).await?;
        ranked.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(a.id.cmp(&b.id)));
        for (place, (track, _)) in ranked.into_iter().take(limit * 2).enumerate() {
            places
                .entry(track.id)
                .and_modify(|(_, best)| *best = (*best).min(place))
                .or_insert((track, place));
        }
    }
    let ranked = places
        .into_values()
        .map(|(track, place)| (track, -(place as f32) * 0.05))
        .collect();
    let excluded: Vec<_> = seeds.iter().map(|seed| seed.id).collect();
    let blocked = blocked_recordings(conn, user, &excluded, false).await?;
    let ids = select(ranked, limit, blocked, None);
    super::flow::ordered(conn, user, after, ids).await
}

pub(super) async fn rank(
    conn: &mut PgConnection,
    user: Uuid,
    mix: Mix,
    seed: Option<&search::Seed>,
) -> Result<(Vec<(Track, f32)>, bool), ApiError> {
    let mut approximate = seed.is_none_or(|s| s.kind != search::Kind::Track);
    let mut kin = HashMap::new();
    let (direct, center) = if let Some(seed) = seed {
        let around = super::draw::around(conn, user, seed).await?;
        approximate |= !around.own;
        let mut songs = Vec::new();
        for (track, score) in around.kin {
            if track.id != seed.id {
                kin.insert(track.id, score);
                songs.push(track);
            }
        }
        (songs, around.center)
    } else {
        let direct = evidence(conn, user, mix).await?;
        let center = if matches!(mix, Mix::Daily | Mix::Discovery) {
            taste_center(conn, &direct).await?
        } else {
            None
        };
        (direct, center)
    };

    let excluded: Vec<_> = seed
        .filter(|s| s.kind == search::Kind::Track)
        .map(|s| s.id)
        .into_iter()
        .collect();
    let (scores, sampled) = neighbor_scores(conn, user, center.as_deref(), &excluded).await?;
    approximate |= sampled;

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
            let nearby = [&scores, &kin]
                .into_iter()
                .filter_map(|scores| scores.get(&track.id).copied())
                .fold(0.0, f32::max);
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

pub(super) async fn neighbor_scores(
    conn: &mut PgConnection,
    user: Uuid,
    center: Option<&[f32]>,
    excluded: &[Uuid],
) -> Result<(HashMap<Uuid, f32>, bool), ApiError> {
    let mut scores = HashMap::<Uuid, f32>::new();
    let mut approximate = false;
    if let Some(center) = center {
        for row in search::neighbors(conn, user, center).await? {
            approximate |= row.approximate;
            if excluded.contains(&row.id) {
                continue;
            }
            if let Some(embedding) = search::normalize(row.embedding) {
                let similarity = search::cosine(center, &embedding);
                if similarity >= search::MIN_SIMILARITY {
                    scores
                        .entry(row.id)
                        .and_modify(|score| *score = score.max(similarity))
                        .or_insert(similarity);
                }
            }
        }
    }
    Ok((scores, approximate))
}

pub(super) async fn start_radio(
    conn: &mut PgConnection,
    user: Uuid,
    center: Option<&[f32]>,
    preferred: Vec<(Track, f32)>,
    excluded: &[Uuid],
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let (scores, _) = neighbor_scores(conn, user, center, excluded).await?;
    let mut candidates: HashMap<_, _> = preferred
        .into_iter()
        .map(|(track, score)| (track.id, (track, score)))
        .collect();
    let remaining: Vec<_> = scores
        .keys()
        .filter(|id| !candidates.contains_key(id))
        .copied()
        .collect();
    candidates.extend(
        tracks(conn, user, &remaining)
            .await?
            .into_iter()
            .map(|track| (track.id, (track, 0.0))),
    );
    let ranked = candidates
        .into_values()
        .filter_map(|(track, priority)| {
            if excluded.contains(&track.id) {
                return None;
            }
            let score = priority
                + scores.get(&track.id).copied().unwrap_or_default()
                + track.feedback() * 0.12;
            Some((track, score))
        })
        .collect();
    let blocked = blocked_recordings(conn, user, excluded, false).await?;
    Ok(select(ranked, limit, blocked, None))
}

pub(super) fn sample_queue(mut candidates: Vec<Track>, limit: usize, deep_cuts: bool) -> Vec<Uuid> {
    if deep_cuts {
        candidates.retain(|track| track.play_count <= DEEP_CUT_MAX_PLAYS);
    }
    candidates.sort_by_cached_key(|track| {
        let plays = if deep_cuts { track.play_count } else { 0 };
        (plays, deep_cuts && track.age.is_some(), OsRng.next_u64())
    });
    let mut seen = Recordings::default();
    candidates
        .iter()
        .filter_map(|track| {
            if !seen.reserve(track) {
                return None;
            }
            Some(best_copy(track, candidates.iter()).id)
        })
        .take(limit)
        .collect()
}

/// Recompute against the current grants and queue on each page. An absent
/// seed selects listener history. A revoked seed must never become history.
pub async fn extend_music(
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
    let mode = if seed.is_some() {
        Mix::Radio
    } else {
        Mix::Daily
    };
    let (mut ranked, approximate) = rank(conn, user, mode, seed.as_ref()).await?;
    ranked.retain(|(track, _)| {
        !excluded.contains(&track.id) && track.age.is_none_or(|days| days >= 1.0)
    });
    let blocked = blocked_recordings(conn, user, excluded, true).await?;
    let tail = tracks(conn, user, &visible[visible.len().saturating_sub(1)..]).await?;
    let ids = select(ranked, limit, blocked, tail.first());
    let last = tail.first().map(|track| track.id);
    let ids = super::flow::ordered(conn, user, last, ids).await?;
    Ok((ids, approximate))
}

pub(super) async fn unique_neighbors(
    conn: &mut PgConnection,
    user: Uuid,
    seed: Uuid,
    results: &mut Vec<search::SimilarItem>,
) -> Result<(), ApiError> {
    let mut blocked = blocked_recordings(conn, user, &[seed], false).await?;
    let ids: Vec<_> = results.iter().map(|item| item.id).collect();
    let mut eligible: HashMap<_, _> = tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|t| (t.id, t))
        .collect();
    results.retain(|item| {
        let Some(track) = eligible.remove(&item.id) else {
            return false;
        };
        blocked.reserve(&track)
    });
    Ok(())
}

pub(super) async fn feature_matches(
    conn: &mut PgConnection,
    user: Uuid,
    scores: &HashMap<Uuid, f32>,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let ids: Vec<_> = scores.keys().copied().collect();
    let ranked = tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|track| {
            let score = scores[&track.id];
            (track, score)
        })
        .collect();
    let blocked = blocked_recordings(conn, user, &[], false).await?;
    Ok(select(ranked, limit, blocked, None))
}

/// The best of the copies of this mix, or the song itself.
fn best_copy<'a>(track: &'a Track, others: impl Iterator<Item = &'a Track>) -> &'a Track {
    others.fold(track, |best, other| {
        if other.song.copy(&track.song) && other.better_than(best) {
            other
        } else {
            best
        }
    })
}

#[derive(Default)]
pub(super) struct Recordings {
    stamps: HashSet<String>,
    recordings: HashSet<String>,
    fingerprints: HashSet<Vec<u8>>,
    /// Songs that are not wanted in another mix either.
    songs: Songs,
    /// Only these mixes are not wanted.
    mixes: Songs,
}

impl Recordings {
    pub(super) fn reserve(&mut self, track: &Track) -> bool {
        if self.contains(track) {
            return false;
        }
        self.stamps.insert(track.stamp.clone());
        self.recordings.extend(track.recording.clone());
        self.fingerprints.extend(track.fingerprint.clone());
        self.songs.insert(&track.song);
        true
    }

    fn contains(&self, track: &Track) -> bool {
        self.songs.has(&track.song) || self.has_copy(track)
    }

    /// Whether it has this recording. Another mix of the song is another one.
    pub(super) fn has_copy(&self, track: &Track) -> bool {
        self.mixes.has_copy(&track.song)
            || self.songs.has_copy(&track.song)
            || self.stamps.contains(&track.stamp)
            || track
                .recording
                .as_ref()
                .is_some_and(|id| self.recordings.contains(id))
            || track
                .fingerprint
                .as_ref()
                .is_some_and(|id| self.fingerprints.contains(id))
    }
}

pub(super) async fn blocked_recordings(
    conn: &mut PgConnection,
    user: Uuid,
    excluded: &[Uuid],
    recent: bool,
) -> Result<Recordings, ApiError> {
    #[derive(sqlx::FromRow)]
    struct Blocked {
        stamp: String,
        recording: Option<String>,
        fingerprint: Option<Vec<u8>>,
        title: String,
        performers: Vec<String>,
        owner: Option<String>,
        whole: bool,
    }
    // A thumbs down is for one mix. What the queue has or what was just heard
    // does not come back in another one.
    let rows: Vec<Blocked> = sqlx::query_as(concat!(
        "WITH wanted AS (
            SELECT unnest($2::uuid[]) AS id, true AS whole
            UNION ALL SELECT li.entity_id, false FROM lists l JOIN list_items li ON l.origin='saved' AND li.origin='saved' AND li.list_id = l.id
                WHERE l.account_id = $1 AND l.type = 'disliked'
            UNION ALL SELECT entity_id, true FROM account_items WHERE position_unit IS NOT NULL AND account_id = $1 AND $3
                AND position_unit = 'ms' AND last_played_at > now() - interval '1 day'
         ), blocked AS (SELECT id, bool_or(whole) AS whole FROM wanted GROUP BY id)
           SELECT f.content_stamp AS stamp,
                  nullif(lower(recording.value), '00000000-0000-0000-0000-000000000000') AS recording,
                  sha256(nullif(p.fingerprint, ''::bytea)) AS fingerprint, t.title, b.whole,
                  coalesce(", performers!("t.id"), ", '{}') AS performers,
                  (SELECT r.title FROM entities a JOIN entities r ON r.id = a.parent_id
                   WHERE a.id = t.parent_id AND NOT ", nobody!("r", "NULL::text"), ") AS owner
           FROM blocked b JOIN entities t ON t.id = b.id AND t.kind = 'track'
           JOIN library_access g ON g.library_id = t.library_id AND g.account_id = $1
           JOIN libraries l ON l.id = t.library_id AND l.removed_at IS NULL
           JOIN entity_files s ON s.entity_id = t.id
           JOIN library_files f ON f.id = s.file_id
           JOIN library_paths r ON r.id = f.library_path_id AND r.library_id = t.library_id
           LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id = t.id
         AND key = 'musicbrainz' ORDER BY ordinal DESC LIMIT 1) recording ON true
           LEFT JOIN sonic_analysis p ON p.file_id = f.id"
    )).bind(user).bind(excluded).bind(recent).fetch_all(conn).await?;
    let mut blocked = Recordings::default();
    for row in rows {
        blocked.stamps.insert(row.stamp);
        blocked.recordings.extend(row.recording);
        blocked.fingerprints.extend(row.fingerprint);
        let song = Song::new(&row.title, &row.performers, row.owner.as_deref());
        if row.whole {
            blocked.songs.insert(&song);
        } else {
            blocked.mixes.insert(&song);
        }
    }
    Ok(blocked)
}

pub(super) fn select(
    mut ranked: Vec<(Track, f32)>,
    limit: usize,
    mut blocked: Recordings,
    tail: Option<&Track>,
) -> Vec<Uuid> {
    select_steps(&mut ranked, limit, &mut blocked, tail, |_, _, score| score)
}

pub(super) fn select_steps(
    ranked: &mut Vec<(Track, f32)>,
    limit: usize,
    blocked: &mut Recordings,
    tail: Option<&Track>,
    score_at: impl Fn(usize, &Track, f32) -> f32,
) -> Vec<Uuid> {
    let mut selected = Vec::new();
    let mut artists = HashMap::<Uuid, u32>::new();
    let mut albums = HashMap::<Uuid, u32>::new();
    let mut previous = tail.map(|track| track.song.clone());
    if let Some(track) = tail {
        albums.insert(track.album, 1);
        artists.insert(track.artist, 1);
    }
    while selected.len() < limit {
        let best = ranked
            .iter()
            .enumerate()
            .filter(|(_, (track, _))| !blocked.contains(track))
            .map(|(index, (track, score))| (index, track, score_at(selected.len(), track, *score)))
            .filter(|(_, _, score)| score.is_finite())
            .map(|(index, track, score)| {
                // Neither the same people twice in a row, nor a cover beside
                // the original.
                let fresh = previous.as_ref().is_none_or(|song| {
                    !song.same_title(&track.song) && !song.shares_people(&track.song)
                });
                let score = score
                    - artists.get(&track.artist).copied().unwrap_or_default() as f32 * 0.28
                    - albums.get(&track.album).copied().unwrap_or_default() as f32 * 0.4;
                (index, track, fresh, score)
            })
            .max_by(|(_, a, fresh_a, score_a), (_, b, fresh_b, score_b)| {
                fresh_a
                    .cmp(fresh_b)
                    .then_with(|| score_a.total_cmp(score_b))
                    .then(b.id.cmp(&a.id))
            });
        let Some((index, ..)) = best else { break };
        // Of the copies of this mix, take the best one that may play here.
        let index = ranked
            .iter()
            .enumerate()
            .filter(|(_, (track, score))| {
                track.song.copy(&ranked[index].0.song)
                    && !blocked.contains(track)
                    && score_at(selected.len(), track, *score).is_finite()
            })
            .fold(index, |best, (at, (track, _))| {
                if track.better_than(&ranked[best].0) {
                    at
                } else {
                    best
                }
            });
        let (track, _) = ranked.swap_remove(index);
        previous = Some(track.song.clone());
        *artists.entry(track.artist).or_default() += 1;
        *albums.entry(track.album).or_default() += 1;
        blocked.reserve(&track);
        selected.push(track.id);
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_cuts_puts_never_played_first_and_skips_frequent_tracks() {
        let track = |id: u128, play_count| Track {
            id: Uuid::from_u128(id),
            album: Uuid::nil(),
            artist: Uuid::nil(),
            title: id.to_string(),
            performers: Vec::new(),
            owner: None,
            song: Song::new(&id.to_string(), &[], None),
            own_album: true,
            lossless: false,
            duration_ms: 0,
            file_id: Uuid::nil(),
            stamp: id.to_string(),
            recording: None,
            fingerprint: None,
            age: (play_count > 0).then_some(1.0),
            play_count,
            finished: false,
            loved: false,
            liked: false,
            backed: false,
        };
        let pool = vec![track(1, 50), track(2, 1), track(3, 0), track(4, 2)];
        assert_eq!(sample_queue(pool, 10, true), [3, 2, 4].map(Uuid::from_u128));
    }
}
