mod builder;
mod seeds;

use std::collections::{BTreeMap, HashSet};

use rand_core::{OsRng, RngCore};
use sqlx::PgConnection;

use super::*;

const MAX_QUEUE: usize = 100;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/music/stations/queue",
            get_with(station_queue, |op| {
                protected(op)
                    .id("musicStationQueue")
                    .tag("Music")
                    .summary("Generate an ordered queue for a library station")
                    .response::<200, Json<Vec<Uuid>>>()
                    .response::<400, Json<super::super::Problem>>()
                    .response::<429, Json<super::super::Problem>>()
            }),
        )
        .api_route(
            "/v1/music/mix",
            post_with(seeds::build_mix, |op| {
                protected(op)
                    .id("buildMusicMix")
                    .tag("Music")
                    .summary("Generate a radio queue from a catalog item or music label")
                    .response::<200, Json<Vec<Uuid>>>()
                    .response::<400, Json<super::super::Problem>>()
                    .response::<404, Json<super::super::Problem>>()
                    .response::<429, Json<super::super::Problem>>()
            }),
        )
        .api_route(
            "/v1/music/mix/preview",
            post_with(builder::preview, |op| {
                protected(op)
                    .id("previewMusicMix")
                    .tag("Music")
                    .summary("Preview a mix from up to ten seeds, to save or play")
                    .response::<200, Json<builder::MixPreview>>()
                    .response::<400, Json<super::super::Problem>>()
                    .response::<404, Json<super::super::Problem>>()
                    .response::<429, Json<super::super::Problem>>()
            }),
        )
        .api_route(
            "/v1/music/seeds",
            get_with(seeds::seed_options, |op| {
                protected(op)
                    .id("musicSeedOptions")
                    .tag("Music")
                    .summary("Suggest genre, mood or style seeds in granted music libraries")
                    .response::<200, Json<Vec<String>>>()
                    .response::<400, Json<super::super::Problem>>()
                    .response::<429, Json<super::super::Problem>>()
            }),
        )
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

fn queue_limit(limit: Option<usize>) -> Result<usize, ApiError> {
    let limit = limit.unwrap_or(50);
    (1..=MAX_QUEUE)
        .contains(&limit)
        .then_some(limit)
        .ok_or_else(invalid)
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum LibraryStation {
    Library,
    DeepCuts,
    TimeTravel,
    RandomAlbum,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StationQuery {
    station: LibraryStation,
    /// A decade start such as 1980. Only accepted for Time Travel.
    decade: Option<i32>,
    /// Track limit, including whole albums for Random Album.
    limit: Option<usize>,
}

fn valid_decade(year: i32) -> bool {
    (1000..=9990).contains(&year) && year % 10 == 0
}

async fn station_queue(
    session: Session,
    State(pool): State<PgPool>,
    Query(input): Query<StationQuery>,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    let limit = queue_limit(input.limit)?;
    if input
        .decade
        .is_some_and(|year| input.station != LibraryStation::TimeTravel || !valid_decade(year))
    {
        return Err(invalid());
    }
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let ids = match input.station {
        LibraryStation::Library | LibraryStation::DeepCuts => {
            let ids = sample(&mut tx, session.user, "track", 16, true).await?;
            let eligible = mixes::tracks(&mut tx, session.user, &ids).await?;
            mixes::sample_queue(eligible, limit, input.station == LibraryStation::DeepCuts)
        }
        LibraryStation::TimeTravel => {
            time_travel(&mut tx, session.user, input.decade, limit).await?
        }
        LibraryStation::RandomAlbum => random_albums(&mut tx, session.user, limit).await?,
    };
    tx.commit().await?;
    Ok(Json(ids))
}

/// Seek into each granted library's title index. Include the start of the index
/// for small catalogs and titles that sort before letters. A second seek inside
/// each letter varies the pool without sorting or counting a whole library.
async fn sample(
    conn: &mut PgConnection,
    user: Uuid,
    kind: &str,
    width: i64,
    random: bool,
) -> Result<Vec<Uuid>, ApiError> {
    let mut pivots: Vec<_> = ["", "0", "α", "а", "א", "ا", "ก", "あ", "中", "가"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    for first in b'a'..=b'z' {
        pivots.push(char::from(first).to_string());
        if random {
            let second = b'a' + (OsRng.next_u32() % 26) as u8;
            pivots.push(format!("{}{}", char::from(first), char::from(second)));
        }
    }
    Ok(sqlx::query_scalar(
        "WITH music AS MATERIALIZED (
             SELECT g.library_id FROM library_access g JOIN libraries l ON l.id = g.library_id
             WHERE g.account_id = $1 AND l.kind = 'music' AND l.removed_at IS NULL
         ) SELECT DISTINCT candidate.id FROM music
         CROSS JOIN unnest($3::text[]) pivot(title)
         CROSS JOIN LATERAL (
             SELECT e.id FROM entities e WHERE e.library_id = music.library_id
               AND e.kind = $2 AND e.available AND e.sort_title >= pivot.title
             ORDER BY e.sort_title, e.id LIMIT $4
         ) candidate",
    )
    .bind(user)
    .bind(kind)
    .bind(pivots)
    .bind(width)
    .fetch_all(conn)
    .await?)
}

async fn time_travel(
    conn: &mut PgConnection,
    user: Uuid,
    decade: Option<i32>,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let ids: Vec<Uuid> = if let Some(decade) = decade {
        sqlx::query_scalar(
            "WITH music AS MATERIALIZED (
                 SELECT g.library_id FROM library_access g JOIN libraries l ON l.id = g.library_id
                 WHERE g.account_id = $1 AND l.kind = 'music' AND l.removed_at IS NULL
             ), dated AS MATERIALIZED (
                 SELECT e.id, kind FROM music
                 CROSS JOIN generate_series($2::integer, $2 + 9) release(year)
                 CROSS JOIN (VALUES ('track', 64), ('album', 8)) sample(kind, width)
                 CROSS JOIN LATERAL (
                     SELECT e.id FROM entities e WHERE e.library_id = music.library_id AND e.available
                       AND e.kind = sample.kind AND e.year = release.year
                     ORDER BY e.id LIMIT sample.width
                 ) e
             ) SELECT id FROM dated WHERE kind = 'track'
             UNION SELECT t.id FROM dated a CROSS JOIN LATERAL (
                 SELECT id FROM entities WHERE parent_id = a.id AND kind = 'track' AND available
                 ORDER BY id LIMIT 16
             ) t WHERE a.kind = 'album'",
        )
        .bind(user)
        .bind(decade)
        .fetch_all(&mut *conn)
        .await?
    } else {
        let mut ids = sample(conn, user, "track", 16, true).await?;
        // Include releases with dated tracks even when their titles fall outside the sample.
        ids.extend(sqlx::query_scalar::<_, Uuid>(
            "SELECT e.id FROM library_access g JOIN libraries l ON l.id = g.library_id
             CROSS JOIN (VALUES ('track'), ('album')) k(kind)
             CROSS JOIN LATERAL (
                 SELECT id FROM entities WHERE library_id = l.id AND kind = k.kind AND available
                   AND year BETWEEN 1000 AND 9999 ORDER BY year DESC NULLS LAST, id LIMIT 64
             ) x CROSS JOIN LATERAL (
                 SELECT x.id WHERE k.kind = 'track'
                 UNION ALL (SELECT id FROM entities WHERE parent_id = x.id AND kind = 'track' AND available
                     AND k.kind = 'album' ORDER BY id LIMIT 4)
             ) e WHERE g.account_id = $1 AND l.kind = 'music' AND l.removed_at IS NULL",
        ).bind(user).fetch_all(&mut *conn).await?);
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    let eligible = mixes::tracks(conn, user, &ids).await?;
    let playable: Vec<_> = eligible.iter().map(|track| track.id).collect();
    let years = mixes::years(conn, &playable).await?;
    let mut by_decade = BTreeMap::<i32, HashSet<Uuid>>::new();
    for (id, year) in years {
        by_decade.entry(year / 10 * 10).or_default().insert(id);
    }
    let choices = by_decade.len();
    let chosen = match decade {
        Some(year) => by_decade.remove(&year),
        None if choices == 0 => None,
        None => by_decade
            .into_values()
            .nth(OsRng.next_u32() as usize % choices),
    };
    Ok(chosen.map_or_else(Vec::new, |ids| {
        mixes::sample_queue(
            eligible
                .into_iter()
                .filter(|track| ids.contains(&track.id))
                .collect(),
            limit,
            false,
        )
    }))
}

async fn random_albums(
    conn: &mut PgConnection,
    user: Uuid,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let albums = sample(conn, user, "album", 8, true).await?;
    let groups: Vec<Vec<Uuid>> = sqlx::query_scalar(
        "WITH shuffled AS MATERIALIZED (
             SELECT id, random() AS position FROM unnest($1::uuid[]) a(id) ORDER BY position LIMIT 128
         ) SELECT ARRAY(SELECT track.id FROM (
                 SELECT t.id, t.sort_title FROM entities t WHERE t.parent_id = a.id AND t.kind = 'track'
                 ORDER BY t.id LIMIT $2 + 1
             ) track LEFT JOIN music_tracks m ON m.id = track.id
             ORDER BY m.disc_number, m.track_number, track.sort_title, track.id)
         FROM shuffled a ORDER BY a.position",
    )
    .bind(albums)
    .bind(limit as i64)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<_> = groups
        .iter()
        .filter(|album| album.len() <= limit)
        .flatten()
        .copied()
        .collect();
    let playable: HashSet<_> = mixes::tracks(conn, user, &ids)
        .await?
        .into_iter()
        .map(|track| track.id)
        .collect();
    Ok(whole_albums(groups, &playable, limit))
}

fn whole_albums(groups: Vec<Vec<Uuid>>, playable: &HashSet<Uuid>, limit: usize) -> Vec<Uuid> {
    let mut queue = Vec::new();
    for album in groups {
        if album.len() <= limit - queue.len() && album.iter().all(|id| playable.contains(id)) {
            queue.extend(album);
        }
    }
    queue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_radio_skips_incomplete_albums_and_keeps_track_order() {
        let [a, b, c, missing, d, e] = [1, 2, 3, 4, 5, 6].map(Uuid::from_u128);
        let groups = vec![vec![c, missing], vec![b, a], vec![d, e], vec![c]];
        assert_eq!(
            whole_albums(groups, &HashSet::from([a, b, c, d, e]), 3),
            vec![b, a, c]
        );
    }

    #[test]
    fn station_inputs_require_a_decade_boundary_and_bounded_queue() {
        assert!(valid_decade(1980));
        assert!(!valid_decade(1987));
        assert!(queue_limit(Some(0)).is_err());
        assert!(queue_limit(Some(101)).is_err());
    }
}
