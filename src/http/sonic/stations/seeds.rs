use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::*;

const MAX_LABEL_BYTES: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum MusicLabelKind {
    Genre,
    Mood,
    Style,
}

impl MusicLabelKind {
    fn name(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Mood => "mood",
            Self::Style => "style",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum MusicMixSeed {
    Artist {
        id: Uuid,
    },
    Album {
        id: Uuid,
    },
    Track {
        id: Uuid,
    },
    /// A sonic journey includes both selected tracks. Request 3 to 30 songs.
    Journey {
        from: Uuid,
        to: Uuid,
    },
    Genre {
        value: String,
    },
    Mood {
        value: String,
    },
    Style {
        value: String,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MusicMixRequest {
    seed: MusicMixSeed,
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MusicSeedQuery {
    kind: MusicLabelKind,
    q: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn build_mix(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<MusicMixRequest>,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    use MusicMixSeed::*;

    let limit = queue_limit(input.limit)?;
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let user = session.user;
    let ids = match input.seed {
        Artist { id } => for_item(&mut tx, user, id, search::Kind::Artist, limit).await?,
        Album { id } => for_item(&mut tx, user, id, search::Kind::Album, limit).await?,
        Track { id } => for_item(&mut tx, user, id, search::Kind::Track, limit).await?,
        Journey { from, to } => {
            if from == to || limit < 3 {
                return Err(invalid());
            }
            super::super::dj::journey(&mut tx, user, from, to, limit.min(30)).await?
        }
        Genre { value } => for_label(&mut tx, user, MusicLabelKind::Genre, &value, limit).await?,
        Mood { value } => for_label(&mut tx, user, MusicLabelKind::Mood, &value, limit).await?,
        Style { value } => for_label(&mut tx, user, MusicLabelKind::Style, &value, limit).await?,
    };
    tx.commit().await?;
    Ok(Json(ids))
}

pub(super) fn label_key(value: &str) -> String {
    value.trim().to_lowercase()
}

pub(super) async fn seed_options(
    session: Session,
    State(pool): State<PgPool>,
    Query(input): Query<MusicSeedQuery>,
) -> Result<Json<Vec<String>>, ApiError> {
    let limit = input.limit.unwrap_or(20);
    let q = input.q.as_deref().unwrap_or_default();
    if !(1..=50).contains(&limit) || q.len() > MAX_LABEL_BYTES {
        return Err(invalid());
    }
    let q = label_key(q);
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let tracks = label_sample(&mut tx, session.user).await?;
    let labels = labels(&mut tx, &tracks, Some(input.kind)).await?;
    let mut names = BTreeMap::<String, String>::new();
    for (_, _, name) in labels {
        let key = label_key(&name);
        if !key.is_empty() && key.contains(&q) {
            names
                .entry(key)
                .and_modify(|prior| {
                    if name < *prior {
                        prior.clone_from(&name);
                    }
                })
                .or_insert(name);
        }
    }
    let mut matches: Vec<_> = names.into_iter().collect();
    matches.sort_by_key(|(key, _)| !key.starts_with(&q));
    tx.commit().await?;
    Ok(Json(
        matches
            .into_iter()
            .take(limit)
            .map(|(_, name)| name)
            .collect(),
    ))
}

async fn for_item(
    conn: &mut PgConnection,
    user: Uuid,
    id: Uuid,
    kind: search::Kind,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let seed = search::seed(conn, user, id).await?;
    if seed.kind != kind {
        return Err(hidden());
    }
    let center = search::seed_center(conn, &seed).await?;
    let mut excluded = vec![id];
    let mut queue =
        mixes::start_radio(conn, user, center.as_deref(), Vec::new(), &excluded, limit).await?;
    if queue.len() == limit {
        return Ok(queue);
    }
    excluded.extend(&queue);
    let source_ids = item_tracks(conn, id, kind).await?;
    let sources = mixes::tracks(conn, user, &source_ids).await?;
    let evidence: Vec<_> = if kind == search::Kind::Track {
        sources.iter().filter(|track| track.id == id).collect()
    } else {
        sources.iter().take(32).collect()
    };
    let wanted: HashSet<_> = labels(conn, &evidence, None)
        .await?
        .into_iter()
        .map(|(_, kind, value)| (kind, label_key(&value)))
        .collect();
    let mut preferred: Vec<_> = sources.into_iter().map(|track| (track, 0.25)).collect();
    if !wanted.is_empty() {
        let candidates = label_sample(conn, user).await?;
        let labels = labels(conn, &candidates, None).await?;
        let mut matches = BTreeMap::<_, BTreeSet<_>>::new();
        for (track, kind, value) in labels {
            let item = (kind, label_key(&value));
            if wanted.contains(&item) {
                matches.entry(track).or_default().insert(item);
            }
        }
        let source_ids: HashSet<_> = preferred.iter().map(|(track, _)| track.id).collect();
        preferred.extend(candidates.into_iter().filter_map(|track| {
            let shared = matches.get(&track.id)?.len();
            (!source_ids.contains(&track.id))
                .then_some((track, 1.0 + (shared.min(4) as f32 * 0.25)))
        }));
    }
    let more =
        mixes::start_radio(conn, user, None, preferred, &excluded, limit - queue.len()).await?;
    queue.extend(more);
    Ok(queue)
}

pub(super) async fn item_tracks(
    conn: &mut PgConnection,
    id: Uuid,
    kind: search::Kind,
) -> Result<Vec<Uuid>, ApiError> {
    let sql = match kind {
        search::Kind::Track => {
            "SELECT $1::uuid UNION ALL
             (SELECT t.id FROM entities seed JOIN entities t ON t.parent_id = seed.parent_id
              WHERE seed.id = $1 AND t.kind = 'track' AND t.available AND t.id <> seed.id
              ORDER BY t.id LIMIT 48)"
        }
        search::Kind::Album => {
            "SELECT id FROM entities WHERE parent_id = $1 AND kind = 'track'
             AND available ORDER BY id LIMIT 96"
        }
        search::Kind::Artist => {
            "WITH albums AS MATERIALIZED (
                 SELECT id FROM entities WHERE parent_id = $1 AND kind = 'album' AND available
                 ORDER BY id LIMIT 16
             ) SELECT t.id FROM albums a CROSS JOIN LATERAL (
                 SELECT id FROM entities WHERE parent_id = a.id AND kind = 'track' AND available
                 ORDER BY id LIMIT 8
             ) t"
        }
    };
    Ok(sqlx::query_scalar(sql).bind(id).fetch_all(conn).await?)
}

async fn for_label(
    conn: &mut PgConnection,
    user: Uuid,
    kind: MusicLabelKind,
    value: &str,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    if value.trim().is_empty() || value.len() > MAX_LABEL_BYTES {
        return Err(invalid());
    }
    let expected = label_key(value);
    let mut ids = sample(conn, user, "track", 24, false).await?;
    if kind == MusicLabelKind::Genre {
        ids.extend(genre_tracks(conn, user, value.trim(), 256).await?);
        ids.sort_unstable();
        ids.dedup();
    }
    let tracks = mixes::tracks(conn, user, &ids).await?;
    let matched: HashSet<_> = labels(conn, &tracks, Some(kind))
        .await?
        .into_iter()
        .filter_map(|(id, _, value)| (label_key(&value) == expected).then_some(id))
        .collect();
    let preferred: Vec<_> = tracks
        .into_iter()
        .filter(|track| matched.contains(&track.id))
        .map(|track| (track, 1.0))
        .collect();
    let files: Vec<_> = preferred.iter().map(|(track, _)| track.file_id).collect();
    let embeddings: Vec<Vec<f32>> = if files.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "SELECT embedding FROM unnest($1::uuid[]) x(id)
             JOIN sonic_analysis a ON a.file_id = x.id AND a.model_version = $2
             WHERE embedding IS NOT NULL ORDER BY a.file_id LIMIT 48",
        )
        .bind(files)
        .bind(VERSION)
        .fetch_all(&mut *conn)
        .await?
    };
    let center = search::center(embeddings.into_iter().map(|vector| (vector, 1.0)));
    mixes::start_radio(conn, user, center.as_deref(), preferred, &[], limit).await
}

/// Exact genre values can also seed a mix outside the title sample.
pub(super) async fn genre_tracks(
    conn: &mut PgConnection,
    user: Uuid,
    genre: &str,
    matches: i64,
) -> Result<Vec<Uuid>, ApiError> {
    Ok(sqlx::query_scalar(
        "WITH indexed AS MATERIALIZED (
             SELECT entity_id FROM entities_details WHERE key = 'genre' AND value = heya_genre($2)
               AND octet_length(value) <= 2500 ORDER BY entity_id LIMIT $3
         ), granted AS MATERIALIZED (
             SELECT e.id, e.kind FROM indexed d JOIN entities e ON e.id = d.entity_id AND e.available
             JOIN library_access g ON g.library_id = e.library_id AND g.account_id = $1
             JOIN libraries l ON l.id = e.library_id AND l.kind = 'music' AND l.removed_at IS NULL
         ), albums AS MATERIALIZED (
             SELECT id FROM granted WHERE kind = 'album'
             UNION SELECT a.id FROM granted r CROSS JOIN LATERAL (
                 SELECT id FROM entities WHERE parent_id = r.id AND kind = 'album' AND available
                 ORDER BY id LIMIT 4
             ) a WHERE r.kind = 'artist'
         ) SELECT id FROM granted WHERE kind = 'track'
         UNION SELECT t.id FROM albums a CROSS JOIN LATERAL (
             SELECT id FROM entities WHERE parent_id = a.id AND kind = 'track' AND available
             ORDER BY id LIMIT 12
         ) t",
    ).bind(user).bind(genre).bind(matches).fetch_all(conn).await?)
}

async fn label_sample(conn: &mut PgConnection, user: Uuid) -> Result<Vec<mixes::Track>, ApiError> {
    let ids = sample(conn, user, "track", 24, false).await?;
    mixes::tracks(conn, user, &ids).await
}

pub(super) async fn labels<T: std::borrow::Borrow<mixes::Track>>(
    conn: &mut PgConnection,
    items: &[T],
    kind: Option<MusicLabelKind>,
) -> Result<Vec<(Uuid, String, String)>, ApiError> {
    let (ids, files): (Vec<_>, Vec<_>) = items
        .iter()
        .map(|entry| {
            let track = entry.borrow();
            (track.id, track.file_id)
        })
        .unzip();
    Ok(sqlx::query_as(
        "WITH kinds AS (SELECT kind FROM (VALUES ('genre'),('style'),('mood')) k(kind)
                 WHERE $4::text IS NULL OR kind = $4), tags AS (
             SELECT t.id, k.kind, d.value FROM unnest($1::uuid[]) x(id)
             JOIN entities t ON t.id = x.id JOIN entities a ON a.id = t.parent_id
             CROSS JOIN kinds k CROSS JOIN LATERAL (
                 SELECT value FROM entities_details d WHERE d.entity_id IN (t.id, a.id, a.parent_id)
                   AND d.key = k.kind AND octet_length(d.value) <= 200 LIMIT 48
             ) d
             UNION ALL
             -- One tag often lists several names.
             SELECT x.id, k.kind, v.value FROM unnest($1::uuid[], $2::uuid[]) x(id, file_id)
             CROSS JOIN kinds k JOIN library_files_details d ON d.file_id = x.file_id
               AND d.key = 'probe_music_tag_' || k.kind
             CROSS JOIN LATERAL regexp_split_to_table(d.value, '[,;]') v(value)
             UNION ALL
             SELECT x.id, 'style', replace(s.name, '---', ' / ') FROM unnest($1::uuid[], $2::uuid[]) x(id, file_id)
             JOIN sonic_analysis a ON a.file_id = x.file_id AND a.model_version = $3
             CROSS JOIN LATERAL unnest(a.styles, a.style_scores) s(name, score)
             WHERE ($4 IS NULL OR $4 = 'style') AND s.score > 0
             UNION ALL
             SELECT x.id, 'mood', substr(s.name, 6) FROM unnest($1::uuid[], $2::uuid[]) x(id, file_id)
             JOIN sonic_analysis a ON a.file_id = x.file_id AND a.model_version = $3
             CROSS JOIN LATERAL unnest(a.tags, a.tag_scores) s(name, score)
             WHERE ($4 IS NULL OR $4 = 'mood') AND starts_with(s.name, 'mood_') AND s.score >= 0.5
         ) SELECT id, kind, btrim(value) FROM tags WHERE octet_length(btrim(value)) BETWEEN 1 AND 200",
    )
    .bind(ids)
    .bind(files)
    .bind(VERSION)
    .bind(kind.map(MusicLabelKind::name))
    .fetch_all(conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_seed_requires_the_fields_for_its_kind() {
        assert!(
            serde_json::from_str::<MusicMixRequest>(r#"{"seed":{"kind":"genre","value":"Jazz"}}"#)
                .is_ok()
        );
        assert!(
            serde_json::from_str::<MusicMixRequest>(r#"{"seed":{"kind":"track","value":"Jazz"}}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<MusicMixRequest>(
                r#"{"seed":{"kind":"mood","value":"calm","id":"ignored"}}"#
            )
            .is_err()
        );
        assert_eq!(label_key(" Jazz  "), "jazz");
    }
}
