use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ApiError, VERSION, hidden};

const DIMENSIONS: usize = 1280;
const SHORTLIST: i64 = 512;
const BUCKET_LIMIT: i64 = 128;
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

pub(super) struct Seed {
    pub id: Uuid,
    pub kind: Kind,
    library: Uuid,
}

pub(super) async fn seed(conn: &mut PgConnection, user: Uuid, id: Uuid) -> Result<Seed, ApiError> {
    let (kind, library): (String, Uuid) = sqlx::query_as(
        "SELECT i.kind, i.library_id FROM media_item i
         JOIN library_access a USING (library_id) JOIN library l ON l.id = i.library_id
         WHERE i.id = $1 AND a.account_id = $2 AND i.available AND l.kind = 'music'",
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
                     SELECT p.stamp, p.embedding FROM media_source s
                     JOIN library_file f ON f.id = s.file_id
                     JOIN sonic_profile p ON p.stamp = f.stamp AND p.version = $3
                     WHERE s.item_id = t.id AND f.library_id = g.library_id AND p.embedding IS NOT NULL
                         AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe)
                     ORDER BY s.position, f.id LIMIT 1
                 ) p LIMIT $4) p"
            )
        };
    }
    let query = match kind {
        Kind::Track => seed_tracks!("SELECT g.id"),
        Kind::Album => seed_tracks!(
            "SELECT id FROM media_item
             WHERE library_id = g.library_id AND parent_id = g.id AND kind = 'track' AND available
             ORDER BY number, title LIMIT 256"
        ),
        Kind::Artist => seed_tracks!(
            "SELECT t.id FROM (
                 SELECT id FROM media_item
                 WHERE library_id = g.library_id AND parent_id = g.id AND kind = 'album' AND available
                 ORDER BY number, title LIMIT 64
             ) a CROSS JOIN LATERAL (
                 SELECT id, number FROM media_item
                 WHERE library_id = g.library_id AND parent_id = a.id AND kind = 'track' AND available
                 ORDER BY number, title LIMIT 8
             ) t ORDER BY t.number, a.id, t.id LIMIT 256"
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

/// Retrieve indexed candidates inside each granted library. Fetch full vectors
/// only for the final shortlist. Small catalogs can rank every available stamp.
pub(super) async fn neighbors(
    conn: &mut PgConnection,
    user: Uuid,
    vector: &[f32],
) -> Result<Vec<Neighbor>, ApiError> {
    Ok(sqlx::query_as(
        "WITH grants AS MATERIALIZED (
             SELECT a.library_id FROM library_access a JOIN library l ON l.id = a.library_id
             WHERE a.account_id = $1 AND l.kind = 'music'
         ), small AS MATERIALIZED (
             SELECT g.library_id, s.stamp FROM grants g
             CROSS JOIN LATERAL (
                 SELECT stamp FROM sonic_search
                 WHERE library_id = g.library_id AND version = $2 AND band = 1
                 ORDER BY bucket, stamp LIMIT $4 + 1
             ) s LIMIT $4 + 1
         ), probes AS MATERIALIZED (
             SELECT (((n - 1) % 8) + 1)::smallint AS band, bucket
             FROM unnest(sonic_bands($3)) WITH ORDINALITY AS b(bucket, n)
         ), approximate AS (
             SELECT g.library_id, s.stamp FROM grants g CROSS JOIN probes b
             CROSS JOIN LATERAL (
                 SELECT stamp FROM sonic_search
                 WHERE library_id = g.library_id AND version = $2
                     AND band = b.band AND bucket = b.bucket
                 ORDER BY stamp LIMIT $5
             ) s
             WHERE (SELECT count(*) FROM small) > $4
             GROUP BY g.library_id, s.stamp
             ORDER BY count(*) DESC, s.stamp, g.library_id LIMIT $4
         ), shortlist AS MATERIALIZED (
             SELECT library_id, stamp FROM small WHERE (SELECT count(*) FROM small) <= $4
             UNION ALL
             SELECT library_id, stamp FROM approximate
         )
         SELECT t.*, s.library_id, p.stamp, p.embedding,
             (SELECT count(*) FROM small) > $4 AS approximate FROM shortlist s
         CROSS JOIN LATERAL (
             SELECT stamp, embedding FROM sonic_profile
             WHERE stamp = s.stamp AND version = $2 AND embedding IS NOT NULL
             LIMIT 1
         ) p
         CROSS JOIN LATERAL (
             SELECT i.id, i.title, a.id AS album, a.title AS album_title,
                 r.id AS artist, r.title AS artist_title
             FROM library_file f JOIN media_source m ON m.file_id = f.id
             JOIN media_item i ON i.id = m.item_id AND i.library_id = f.library_id
                 AND i.available AND i.kind = 'track'
             JOIN media_item a ON a.id = i.parent_id AND a.library_id = f.library_id
                 AND a.available AND a.kind = 'album'
             JOIN media_item r ON r.id = a.parent_id AND r.library_id = f.library_id
                 AND r.available AND r.kind = 'artist'
             WHERE f.library_id = s.library_id AND f.stamp = s.stamp
                 AND f.probe->>'encrypted' IS DISTINCT FROM 'true'
                 AND NOT EXISTS (SELECT FROM profile_entry e WHERE e.account_id=$1
                     AND e.section='reactions' AND e.item_id=i.id AND e.value='-1'::jsonb)
                 AND sonic_indexable(f.class, f.missing_since, f.retired, f.probe)
             ORDER BY f.id LIMIT 2
         ) t",
    )
    .bind(user)
    .bind(VERSION)
    .bind(vector)
    .bind(SHORTLIST)
    .bind(BUCKET_LIMIT)
    .fetch_all(conn)
    .await?)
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
    neighbors: Vec<Neighbor>,
) -> Result<Vec<SimilarItem>, ApiError> {
    let approximate = seed.kind != Kind::Track || neighbors.iter().any(|row| row.approximate);
    let reason = if seed.kind == Kind::Track { "Similar sound" } else { "Similar sound across sampled tracks" };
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
            (score > 0.0).then_some((SimilarItem { id, title, score, approximate, reason }, library))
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
            "SELECT id, lower(ids->>'musicbrainz') FROM media_item WHERE id=ANY($1)
             AND ids->>'musicbrainz' ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
             AND ids->>'musicbrainz'<>'00000000-0000-0000-0000-000000000000'",
        ).bind(ids).fetch_all(conn).await?;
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
