use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ApiError, VERSION, hidden};

const DIMENSIONS: usize = 1280;
const SHORTLIST: i64 = 512;
/// Projection matches that are ranked before their access is checked.
const RANKED: i64 = 16 * SHORTLIST;
const SEED_SAMPLES: i64 = 48;
const GROUP_LIMIT: usize = 32;
const GROUP_SAMPLES: i64 = 12;
pub(super) const MIN_SIMILARITY: f32 = 0.25;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Track,
    Album,
    Artist,
}

#[derive(Clone, Copy)]
pub(super) struct Seed {
    pub id: Uuid,
    pub kind: Kind,
    library: Uuid,
}

pub(super) async fn seed(conn: &mut PgConnection, user: Uuid, id: Uuid) -> Result<Seed, ApiError> {
    let (kind, library): (String, Uuid) = sqlx::query_as(
        "SELECT i.kind, i.library_id FROM entities i
         JOIN library_access a USING (library_id) JOIN libraries l ON l.id = i.library_id
         WHERE i.id = $1 AND a.account_id = $2 AND i.available AND l.kind = 'music'
           AND l.removed_at IS NULL",
    )
    .bind(id)
    .bind(user)
    .fetch_one(conn)
    .await?;
    let kind = match kind.as_str() {
        "track" => Kind::Track,
        "album" => Kind::Album,
        "artist" => Kind::Artist,
        _ => return Err(hidden()),
    };
    Ok(Seed { id, kind, library })
}

/// The album of a song, or the artist of an album. Compilations have no artist:
/// what "Various Artists" sounds like says nothing about one of them.
pub(super) async fn parent(conn: &mut PgConnection, seed: &Seed) -> Result<Option<Seed>, ApiError> {
    let kind = match seed.kind {
        Kind::Track => Kind::Album,
        Kind::Album => Kind::Artist,
        Kind::Artist => return Ok(None),
    };
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT p.id FROM entities e JOIN entities p ON p.id = e.parent_id WHERE e.id = $1
           AND NOT (p.kind = 'artist' AND (
               lower(p.title) IN ('various artists', '[unknown]') OR EXISTS (
                   SELECT FROM entities_details d WHERE d.entity_id = p.id AND d.key = 'musicbrainz'
                     AND lower(d.value) IN ('89ad4ac3-39f7-470e-963a-56509c546377',
                                            '125ec42a-7229-4250-afc5-e057484327fe'))))",
    )
    .bind(seed.id)
    .fetch_optional(conn)
    .await?;
    Ok(id.map(|id| Seed {
        id,
        kind,
        library: seed.library,
    }))
}

/// The sound of the seed itself. See `draw::around` for one without analysis.
pub(super) async fn seed_center(
    conn: &mut PgConnection,
    seed: &Seed,
) -> Result<Option<Vec<f32>>, ApiError> {
    let mut centers = centers(conn, seed.kind, &[seed.id], &[seed.library], SEED_SAMPLES).await?;
    Ok(centers.remove(&seed.id))
}

async fn centers(
    conn: &mut PgConnection,
    kind: Kind,
    ids: &[Uuid],
    libraries: &[Uuid],
    samples: i64,
) -> Result<BTreeMap<Uuid, Vec<f32>>, ApiError> {
    macro_rules! seed_tracks {
        ($tracks:literal) => {
            concat!(
                "SELECT g.id, p.stamp, p.embedding
                 FROM unnest($1::uuid[], $2::uuid[]) AS g(id, library_id)
                 CROSS JOIN LATERAL (
                 SELECT p.stamp, p.embedding FROM (",
                $tracks,
                ") t
                 CROSS JOIN LATERAL (
                     SELECT f.content_stamp AS stamp, p.embedding FROM entity_files s
                     JOIN library_files f ON f.id = s.file_id
                     JOIN library_paths r ON r.id = f.library_path_id AND r.library_id = g.library_id
                     JOIN sonic_analysis p ON p.file_id = f.id AND p.model_version = $3
                     WHERE s.entity_id = t.id AND p.embedding IS NOT NULL
                       AND f.class = 'primary' AND f.status = 'ok'
                       AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
                       AND EXISTS (SELECT FROM file_streams a WHERE a.file_id = f.id AND a.kind = 'audio')
                     ORDER BY s.part_number, f.id LIMIT 1
                 ) p LIMIT $4) p"
            )
        };
    }
    let query = match kind {
        Kind::Track => seed_tracks!("SELECT g.id"),
        Kind::Album => seed_tracks!(
            "SELECT e.id FROM entities e JOIN music_tracks t ON t.id = e.id
             WHERE e.library_id = g.library_id AND e.parent_id = g.id AND e.available
             ORDER BY t.disc_number, t.track_number, e.sort_title, e.id LIMIT 256"
        ),
        Kind::Artist => seed_tracks!(
            "SELECT t.id FROM (
                 SELECT id FROM entities
                 WHERE library_id = g.library_id AND parent_id = g.id AND kind = 'album' AND available
                 ORDER BY release_date, sort_title, id LIMIT 64
             ) a CROSS JOIN LATERAL (
                 SELECT e.id, m.disc_number, m.track_number FROM entities e
                 JOIN music_tracks m ON m.id = e.id
                 WHERE e.library_id = g.library_id AND e.parent_id = a.id AND e.available
                 ORDER BY m.disc_number, m.track_number, e.sort_title, e.id LIMIT 8
             ) t ORDER BY t.disc_number, t.track_number, a.id, t.id LIMIT 256"
        ),
    };
    let profiles: Vec<(Uuid, String, Vec<f32>)> = sqlx::query_as(query)
        .bind(ids)
        .bind(libraries)
        .bind(VERSION)
        .bind(samples)
        .fetch_all(conn)
        .await?;
    let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
    for (id, stamp, embedding) in profiles {
        groups.entry(id).or_default().insert(stamp, embedding);
    }
    Ok(groups
        .into_iter()
        .filter_map(|(id, profiles)| {
            let mean = center(profiles.into_values().map(|vector| (vector, 1.0)))?;
            Some((id, mean))
        })
        .collect())
}

#[derive(sqlx::FromRow)]
pub(super) struct Neighbor {
    pub id: Uuid,
    library_id: Uuid,
    pub title: String,
    pub album: Uuid,
    pub album_title: String,
    pub artist: Uuid,
    pub artist_title: String,
    pub stamp: String,
    pub embedding: Vec<f32>,
    pub approximate: bool,
}

/// The weight of a track's matching bands: one for a probed bucket, two for the
/// exact one. A subquery over `unnest` costs three times as much per track.
fn band_score() -> String {
    (1..=crate::sonic::projection::BANDS)
        .map(|band| {
            format!(
                "coalesce((projection_bands[{band}]=ANY($3::integer[]))::int
                     +(projection_bands[{band}]=ANY($5::integer[]))::int,0)"
            )
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Resolve grant-scoped candidates before retrieving full vectors. Use exact
/// scoring through SHORTLIST. Large catalogs can use a half-precision HNSW
/// index with projection bands as a fallback for sparse grants or plain SQL.
///
/// The playable check costs too much to run on every track of a large catalog.
/// The best RANKED projection matches are checked first. Only when they hold
/// too few playable tracks, as for an account with little access, are all of
/// the account's tracks ranked.
pub(super) async fn neighbors(
    conn: &mut PgConnection,
    user: Uuid,
    vector: &[f32],
) -> Result<Vec<Neighbor>, ApiError> {
    let exact = crate::sonic::projection::bands(vector);
    let probes = crate::sonic::projection::probes(&exact);
    // The portable query must parse on databases without the halfvec type.
    let hnsw: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_index WHERE indexrelid=to_regclass('sonic_analysis_neighbors')
            AND indrelid='sonic_analysis'::regclass AND indisvalid)",
    )
    .fetch_one(&mut *conn)
    .await?;
    let nearest = if hnsw {
        "SELECT file_id FROM sonic_analysis
         WHERE embedding IS NOT NULL AND cardinality(embedding)=1280
           AND model_version=$2 AND (SELECT count(*) FROM few)>$4
         ORDER BY embedding::halfvec(1280) <=> ($7::real[])::halfvec(1280) LIMIT $4"
    } else {
        "SELECT NULL::uuid AS file_id WHERE false"
    };
    // Only static SQL is interpolated. The same access, inspection and dislike
    // filters apply to every candidate source.
    let score = band_score();
    let sql = format!(
        "WITH disliked AS MATERIALIZED (
             SELECT li.entity_id FROM lists l JOIN list_items li ON li.list_id = l.id
             WHERE l.account_id = $1 AND l.type = 'disliked'
             UNION SELECT id FROM {shunned} shunned(id)
         ), playable AS NOT MATERIALIZED (
             SELECT p.file_id, r.library_id, f.content_stamp AS stamp, p.projection_bands
             FROM sonic_analysis p JOIN library_files f ON f.id = p.file_id
             JOIN library_paths r ON r.id = f.library_path_id
             JOIN libraries l ON l.id = r.library_id AND l.kind = 'music' AND l.removed_at IS NULL
             JOIN library_access g ON g.library_id = r.library_id AND g.account_id = $1
             WHERE p.model_version = $2 AND p.embedding IS NOT NULL
               AND f.class = 'primary' AND f.status = 'ok'
               AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
               AND EXISTS (SELECT FROM file_streams a WHERE a.file_id = f.id AND a.kind = 'audio')
               AND EXISTS (
                   SELECT FROM entity_files m JOIN entities t ON t.id = m.entity_id
                   WHERE m.file_id = f.id AND t.library_id = r.library_id AND t.available AND t.kind = 'track'
                     AND NOT EXISTS (SELECT FROM disliked d WHERE d.entity_id = t.id)
               )
         ), few AS MATERIALIZED (
             -- Any order: this is every track of a small catalog, or else the
             -- proof that the catalog is large. One by one, or the planner
             -- puts all playable tracks together first.
             SELECT p.* FROM (
                 SELECT file_id FROM sonic_analysis
                 WHERE model_version = $2 AND embedding IS NOT NULL OFFSET 0
             ) a CROSS JOIN LATERAL (
                 SELECT file_id, library_id, stamp FROM playable
                 WHERE playable.file_id = a.file_id LIMIT 1
             ) p LIMIT $4 + 1
         ), nearest AS MATERIALIZED ({nearest}), vector_hits AS MATERIALIZED (
             SELECT p.* FROM nearest n CROSS JOIN LATERAL (
                 SELECT file_id, library_id, stamp FROM playable
                 WHERE playable.file_id = n.file_id LIMIT 1
             ) p
         ), ranked AS MATERIALIZED (
             SELECT file_id, {score} AS score FROM sonic_analysis
             WHERE (SELECT count(*) FROM few) > $4 AND (SELECT count(*) FROM vector_hits) < 128
               AND model_version = $2 AND embedding IS NOT NULL AND projection_bands && $3::integer[]
             ORDER BY score DESC, file_id LIMIT $6
         ), best AS MATERIALIZED (
             SELECT p.* FROM (SELECT * FROM ranked ORDER BY score DESC, file_id) r
             CROSS JOIN LATERAL (
                 SELECT file_id, library_id, stamp FROM playable
                 WHERE playable.file_id = r.file_id LIMIT 1
             ) p
             WHERE NOT EXISTS (SELECT FROM vector_hits h WHERE h.file_id = r.file_id)
             ORDER BY r.score DESC, r.file_id
             LIMIT $4 - (SELECT count(*) FROM vector_hits)
         ), complete AS MATERIALIZED (
             SELECT (SELECT count(*) FROM best) >= $4 - (SELECT count(*) FROM vector_hits)
                    OR (SELECT count(*) FROM ranked) < $6 AS ok
         ), indexed AS MATERIALIZED (
             SELECT * FROM best WHERE (SELECT ok FROM complete)
             UNION ALL (
                 SELECT file_id, library_id, stamp FROM playable
                 WHERE NOT (SELECT ok FROM complete) AND projection_bands && $3::integer[]
                   AND NOT EXISTS (SELECT FROM vector_hits h WHERE h.file_id=playable.file_id)
                 ORDER BY {score} DESC, file_id
                 LIMIT $4 - (SELECT count(*) FROM vector_hits)
             )
         ), candidates AS MATERIALIZED (
             SELECT * FROM vector_hits UNION ALL SELECT * FROM indexed
         ), shortlist AS MATERIALIZED (
             SELECT * FROM candidates
             UNION ALL (
                 SELECT * FROM few WHERE (SELECT count(*) FROM few) <= $4
                 ORDER BY file_id
             )
             UNION ALL (
                 -- A large catalog with few matches is filled from its first files.
                 SELECT * FROM (
                     SELECT file_id, library_id, stamp FROM playable
                     WHERE (SELECT count(*) FROM few) > $4
                       AND (SELECT count(*) FROM candidates) < 128
                     ORDER BY file_id LIMIT $4 + 1
                 ) s
                 WHERE NOT EXISTS (SELECT FROM candidates c WHERE c.file_id=s.file_id)
                 ORDER BY file_id LIMIT $4 - (SELECT count(*) FROM candidates)
             )
         )
         SELECT t.*, s.library_id, s.stamp, p.embedding,
                (SELECT count(*) FROM few) > $4 AS approximate
         FROM shortlist s JOIN sonic_analysis p ON p.file_id = s.file_id
         CROSS JOIN LATERAL (
             SELECT i.id, i.display_title AS title, a.id AS album, a.display_title AS album_title,
                    r.id AS artist, r.display_title AS artist_title
             FROM entity_files m
             JOIN entities i ON i.id = m.entity_id AND i.library_id = s.library_id
                 AND i.available AND i.kind = 'track'
             JOIN entities a ON a.id = i.parent_id AND a.library_id = s.library_id
                 AND a.available AND a.kind = 'album'
             JOIN entities r ON r.id = a.parent_id AND r.library_id = s.library_id
                 AND r.available AND r.kind = 'artist'
             WHERE m.file_id = s.file_id AND NOT EXISTS (SELECT FROM disliked d WHERE d.entity_id = i.id)
             ORDER BY i.id LIMIT 2
         ) t",
        shunned = marked!("disliked")
    );
    let query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user)
        .bind(VERSION)
        .bind(probes)
        .bind(SHORTLIST)
        .bind(exact)
        .bind(RANKED);
    let mut tx = sqlx::Connection::begin(conn).await?;
    // The planner's cost for this query starts JIT compilation, which takes
    // longer than the compiled expressions save.
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    let query = if hnsw {
        // The default HNSW search can return only 40 rows before grants,
        // dislikes and duplicate recordings are filtered. Keep the larger
        // budget local.
        sqlx::query("SET LOCAL hnsw.ef_search = 256")
            .execute(&mut *tx)
            .await?;
        query.bind(vector)
    } else {
        query
    };
    let rows = query.fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}

#[derive(Serialize, JsonSchema)]
pub(super) struct SimilarItem {
    pub id: Uuid,
    title: String,
    score: f32,
    approximate: bool,
    reason: &'static str,
}

pub(super) async fn similar(
    conn: &mut PgConnection,
    seed: &Seed,
    vector: &[f32],
    own: bool,
    neighbors: Vec<Neighbor>,
) -> Result<Vec<SimilarItem>, ApiError> {
    let approximate =
        !own || seed.kind != Kind::Track || neighbors.iter().any(|row| row.approximate);
    let reason = if !own {
        "Similar to the music around it"
    } else if seed.kind == Kind::Track {
        "Similar sound"
    } else {
        "Similar sound across sampled tracks"
    };
    let mut groups = BTreeMap::<_, (_, _, BTreeMap<_, _>)>::new();
    for row in neighbors {
        let (id, title) = match seed.kind {
            Kind::Track => (row.id, row.title),
            Kind::Album => (row.album, row.album_title),
            Kind::Artist => (row.artist, row.artist_title),
        };
        if id != seed.id {
            groups
                .entry(id)
                .or_insert_with(|| (title, row.library_id, BTreeMap::new()))
                .2
                .entry(row.stamp)
                .or_insert(row.embedding);
        }
    }
    let mut matches: Vec<_> = groups
        .into_iter()
        .filter_map(|(id, (title, library, profiles))| {
            let candidate = center(profiles.into_values().map(|vector| (vector, 1.0)))?;
            let score = cosine(vector, &candidate);
            (score > 0.0).then_some((
                SimilarItem {
                    id,
                    title,
                    score,
                    approximate,
                    reason,
                },
                library,
            ))
        })
        .collect();
    let order = |(a, _): &(SimilarItem, _), (b, _): &(SimilarItem, _)| {
        b.score.total_cmp(&a.score).then(a.id.cmp(&b.id))
    };
    matches.sort_by(order);
    if seed.kind != Kind::Track && !matches.is_empty() {
        matches.truncate(GROUP_LIMIT);
        let (ids, libraries): (Vec<_>, Vec<_>) = matches
            .iter()
            .map(|(item, library)| (item.id, *library))
            .unzip();
        let representatives = centers(conn, seed.kind, &ids, &libraries, GROUP_SAMPLES).await?;
        for (item, _) in &mut matches {
            if let Some(center) = representatives.get(&item.id) {
                item.score = cosine(vector, center);
            }
        }
        matches.sort_by(order);
    }
    if seed.kind == Kind::Artist {
        let mut ids: Vec<_> = matches.iter().map(|(item, _)| item.id).collect();
        ids.push(seed.id);
        let identities: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT DISTINCT ON (entity_id) entity_id, lower(value) FROM entities_details
             WHERE entity_id = ANY($1) AND key = 'musicbrainz'
               AND value ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
               AND value <> '00000000-0000-0000-0000-000000000000'
             ORDER BY entity_id, ordinal DESC",
        )
        .bind(ids)
        .fetch_all(conn)
        .await?;
        let by_id: BTreeMap<_, _> = identities.into_iter().collect();
        let mut seen = std::collections::HashSet::new();
        seen.extend(by_id.get(&seed.id));
        matches.retain(|(item, _)| by_id.get(&item.id).is_none_or(|key| seen.insert(key)));
    }
    Ok(matches
        .into_iter()
        .map(|(item, _)| item)
        .filter(|item| item.score >= MIN_SIMILARITY)
        .take(20)
        .collect())
}

/// The songs closest in sound to a track, album or artist, best first.
pub(in crate::http) async fn sounds_like(
    pool: &sqlx::PgPool,
    user: Uuid,
    id: Uuid,
    limit: usize,
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    let _slot = super::search_slot()?;
    let mut tx = super::snapshot(pool).await?;
    let seed = seed(&mut tx, user, id).await?;
    // A seed that is not analyzed yet matches nothing.
    let mut found: Vec<_> = match seed_center(&mut tx, &seed).await? {
        Some(vector) => neighbors(&mut tx, user, &vector)
            .await?
            .into_iter()
            .map(|song| (song.id, cosine(&vector, &song.embedding)))
            .filter(|(_, score)| *score >= MIN_SIMILARITY)
            .collect(),
        None => Vec::new(),
    };
    tx.commit().await?;
    found.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    found.dedup_by_key(|(id, _)| *id);
    found.truncate(limit);
    Ok(found)
}

pub(super) fn normalize(mut vector: Vec<f32>) -> Option<Vec<f32>> {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if vector.len() != DIMENSIONS || !norm.is_finite() || norm <= 1e-8 {
        return None;
    }
    for value in &mut vector {
        *value /= norm;
    }
    Some(vector)
}

pub(super) fn center(vectors: impl Iterator<Item = (Vec<f32>, f32)>) -> Option<Vec<f32>> {
    let mut mean = vec![0.0; DIMENSIONS];
    for (vector, weight) in vectors {
        if let Some(vector) = normalize(vector) {
            for (sum, value) in mean.iter_mut().zip(vector) {
                *sum += value * weight;
            }
        }
    }
    normalize(mean)
}

pub(super) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| x * y)
        .sum::<f32>()
        .clamp(-1.0, 1.0)
}
