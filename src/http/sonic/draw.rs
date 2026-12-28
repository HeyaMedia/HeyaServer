//! Songs drawn from the whole library, and the way from a title without an
//! analysis to the music around it.

use rand_core::{OsRng, RngCore};
use sqlx::PgConnection;

use super::mixes::Track;
use super::stations::{MusicLabelKind, genre_tracks, item_tracks, label_key, labels};
use super::*;

/// Enough places in a table that a draw is not a few whole albums.
const PLACES: f64 = 300.0;
/// Songs that stand for the sound of a genre.
const VOICES: usize = 48;
const GENRES: usize = 3;
const PER_GENRE: i64 = 128;

/// A new order for each queue.
pub(super) fn chance() -> u64 {
    OsRng.next_u64()
}

/// A stable value for one title and one order.
pub(super) fn place(order: u64, id: Uuid) -> u64 {
    let (high, low) = id.as_u64_pair();
    let mut x = high ^ low.rotate_left(31) ^ order.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The same from 0 to 1.
pub(super) fn part(order: u64, id: Uuid) -> f32 {
    (place(order, id) >> 40) as f32 / (1u32 << 24) as f32
}

/// How much of a table to look at first for `wanted` rows, in percent. A small
/// table is read whole.
async fn share(conn: &mut PgConnection, table: &str, wanted: usize) -> Result<f64, ApiError> {
    let (rows, pages): (f64, f64) = sqlx::query_as(
        "SELECT reltuples::float8,relpages::float8 FROM pg_class WHERE oid=to_regclass($1)",
    )
    .bind(table)
    .fetch_one(conn)
    .await?;
    if rows < 20_000.0 || pages < PLACES {
        return Ok(100.0);
    }
    Ok((400.0 * wanted as f64 / rows)
        .max(100.0 * PLACES / pages)
        .min(100.0))
}

/// Random songs or albums of the account's music libraries. The same order
/// draws the same ones while the library stays as it is.
pub(super) async fn titles(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
    wanted: usize,
    order: u64,
) -> Result<Vec<Uuid>, ApiError> {
    let mut percent = share(conn, "entities", wanted).await?;
    loop {
        let mut ids: Vec<Uuid> = sqlx::query_scalar(
            // Only a table can be sampled, so the age is asked here.
            "SELECT e.id FROM public.entities e TABLESAMPLE SYSTEM ($3) REPEATABLE ($4)
             JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
             JOIN libraries l ON l.id=e.library_id AND l.kind='music' AND l.removed_at IS NULL
             WHERE e.kind=$2 AND e.available
               AND coalesce(e.min_age,0)<=(SELECT age_ceiling($1))",
        )
        .bind(user)
        .bind(kind)
        .bind(percent as f32)
        .bind(order as u32 as f64)
        .fetch_all(&mut *conn)
        .await?;
        if ids.len() >= wanted || percent >= 100.0 {
            ids.sort_by_cached_key(|id| place(order, *id));
            ids.truncate(wanted);
            return Ok(ids);
        }
        percent = (percent * 8.0).min(100.0);
    }
}

/// How the analysis writes a style, `Electronic---Trance`, or how Heya shows
/// it, `Electronic / Trance`: both mean the same.
pub(super) fn style_key(value: &str) -> String {
    label_key(&value.replace("---", " / "))
}

/// Random analyzed songs in which the analysis heard a mood or a style, with
/// how sure it was. The surest come first. Without a label, any analyzed song.
pub(super) async fn heard(
    conn: &mut PgConnection,
    user: Uuid,
    label: Option<(MusicLabelKind, &str)>,
    wanted: usize,
    order: u64,
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    let (kind, key) = match label {
        Some((MusicLabelKind::Genre, _)) => return Ok(Vec::new()),
        Some((kind, value)) => (Some(kind.name()), Some(style_key(value))),
        None => (None, None),
    };
    // Few songs have a rare label. Start with more of them.
    let first = if label.is_some() { wanted * 2 } else { wanted };
    let mut percent = share(conn, "sonic_analysis", first).await?;
    loop {
        let found: Vec<(Uuid, f32)> = sqlx::query_as(
            "WITH heard AS MATERIALIZED (
                 SELECT a.file_id,s.score
                 FROM sonic_analysis a TABLESAMPLE SYSTEM ($5) REPEATABLE ($6)
                 CROSS JOIN LATERAL (
                     SELECT 1::real AS score WHERE $3::text IS NULL
                     UNION ALL
                     SELECT max(x.score) FROM unnest(a.styles,a.style_scores) x(name,score)
                     WHERE $3='style' AND x.score>0 AND replace(lower(x.name),'---',' / ')=$4
                     UNION ALL
                     SELECT max(x.score) FROM unnest(a.tags,a.tag_scores) x(name,score)
                     WHERE $3='mood' AND x.score>=0.5 AND lower(x.name)='mood_'||$4
                 ) s
                 WHERE a.model_version=$2 AND a.embedding IS NOT NULL AND s.score IS NOT NULL
             )
             SELECT t.id,h.score FROM heard h
             CROSS JOIN LATERAL (
                 SELECT e.id,e.library_id FROM entity_files m JOIN entities e ON e.id=m.entity_id
                 WHERE m.file_id=h.file_id AND e.kind='track' AND e.available
                 ORDER BY e.id LIMIT 1
             ) t
             JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
             JOIN libraries l ON l.id=t.library_id AND l.kind='music' AND l.removed_at IS NULL
             ORDER BY h.score DESC,t.id LIMIT $7",
        )
        .bind(user)
        .bind(VERSION)
        .bind(kind)
        .bind(&key)
        .bind(percent as f32)
        .bind(order as u32 as f64)
        .bind(wanted as i64)
        .fetch_all(&mut *conn)
        .await?;
        if found.len() >= wanted || percent >= 100.0 {
            return Ok(found);
        }
        percent = (percent * 8.0).min(100.0);
    }
}

/// Where a radio begins.
pub(super) struct Around {
    pub center: Option<Vec<f32>>,
    /// The center is the sound of the seed itself.
    pub own: bool,
    /// Songs that go with a seed without a sound of its own, its album or its
    /// artist: those of its genres, or else any.
    pub kin: Vec<(Track, f32)>,
}

/// The sound of a seed. Most songs of a new library have no analysis yet, so
/// the analyzed songs of its album stand in, then those of its artist, then
/// those of its genres.
pub(super) async fn around(
    conn: &mut PgConnection,
    user: Uuid,
    seed: &search::Seed,
) -> Result<Around, ApiError> {
    let mut place = Some(*seed);
    while let Some(here) = place {
        if let Some(center) = search::seed_center(conn, &here).await? {
            return Ok(Around {
                center: Some(center),
                own: here.id == seed.id,
                kin: Vec::new(),
            });
        }
        place = search::parent(conn, &here).await?;
    }
    let order = chance();
    let mut kin = kin(conn, user, seed, order).await?;
    let mut center = None;
    if kin.is_empty() {
        let ids = titles(conn, user, "track", PER_GENRE as usize, order).await?;
        let any = mixes::tracks(conn, user, &ids).await?;
        kin = any.into_iter().map(|track| (track, 0.0)).collect();
    } else {
        let files: Vec<_> = kin.iter().map(|(track, _)| track.file_id).collect();
        let voices = mixes::embeddings(conn, &files).await?;
        center = search::center(
            voices
                .into_iter()
                .take(VOICES)
                .map(|(_, vector)| (vector, 1.0)),
        );
    }
    Ok(Around {
        center,
        own: false,
        kin,
    })
}

/// Random songs that share a genre with the seed. Its rarest genre says the
/// most: `trance` comes before `electronic`.
pub(super) async fn kin(
    conn: &mut PgConnection,
    user: Uuid,
    seed: &search::Seed,
    order: u64,
) -> Result<Vec<(Track, f32)>, ApiError> {
    let mut own = match seed.kind {
        search::Kind::Track => vec![seed.id],
        kind => item_tracks(conn, seed.id, kind).await?,
    };
    own.truncate(32);
    let own = mixes::tracks(conn, user, &own).await?;
    let mut names: Vec<String> = labels(conn, &own, Some(MusicLabelKind::Genre))
        .await?
        .into_iter()
        .map(|(_, _, name)| label_key(&name))
        .collect();
    names.sort_unstable();
    names.dedup();
    let genres: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM entities_details WHERE key='genre' AND octet_length(value)<=2500
           AND value=ANY(ARRAY(SELECT heya_genre(n) FROM unnest($1::text[]) n))
         GROUP BY value ORDER BY count(*),value LIMIT $2",
    )
    .bind(names)
    .bind(GENRES as i64)
    .fetch_all(&mut *conn)
    .await?;
    let mut scores = std::collections::HashMap::new();
    for (index, genre) in genres.iter().enumerate() {
        for id in genre_tracks(conn, user, genre, PER_GENRE, order).await? {
            let score = 0.7 - 0.1 * index as f32 + 0.3 * part(order, id);
            scores.entry(id).or_insert(score);
        }
    }
    scores.remove(&seed.id);
    let ids: Vec<_> = scores.keys().copied().collect();
    Ok(mixes::tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|track| {
            let score = scores[&track.id];
            (track, score)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_is_known_by_both_of_its_names() {
        assert_eq!(style_key("Electronic---Trance"), "electronic / trance");
        assert_eq!(style_key(" Funk / Soul / Disco"), "funk / soul / disco");
        assert_eq!(style_key("Happy"), "happy");
    }

    #[test]
    fn an_order_is_stable_and_another_one_differs() {
        let ids: Vec<_> = (1..200).map(Uuid::from_u128).collect();
        let sorted = |order| {
            let mut ids = ids.clone();
            ids.sort_by_key(|id| place(order, *id));
            ids
        };
        assert_eq!(sorted(1), sorted(1));
        assert_ne!(sorted(1), sorted(2));
        assert!(ids.iter().all(|id| (0.0..1.0).contains(&part(7, *id))));
    }
}
