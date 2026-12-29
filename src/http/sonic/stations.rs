mod builder;
mod collection;
mod seeds;

use std::collections::HashSet;

use rand_core::{OsRng, RngCore};
use sqlx::PgConnection;

use super::*;

pub(super) use seeds::{MusicLabelKind, genre_tracks, item_tracks, label_key, labels};

const MAX_QUEUE: usize = 100;
/// More than the longest queue: copies and played songs fall out.
const DRAWN: usize = 400;
/// How many decades a time travel tries for a full queue.
const JOURNEYS: usize = 3;

pub fn routes() -> ApiRouter<PgPool> {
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
            let ids = draw::titles(&mut tx, session.user, "track", DRAWN, draw::chance()).await?;
            let eligible = mixes::tracks(&mut tx, session.user, &ids).await?;
            // Deep cuts begin with the songs that nobody played.
            let deep = input.station == LibraryStation::DeepCuts;
            let ids = mixes::sample_queue(eligible, limit, deep);
            if deep {
                ids
            } else {
                flow::ordered(&mut tx, session.user, None, ids).await?
            }
        }
        LibraryStation::TimeTravel => {
            let ids = time_travel(&mut tx, session.user, input.decade, limit).await?;
            flow::ordered(&mut tx, session.user, None, ids).await?
        }
        LibraryStation::RandomAlbum => random_albums(&mut tx, session.user, limit).await?,
    };
    tx.commit().await?;
    Ok(Json(ids))
}

/// Songs of one decade. Without a wish, of any that has enough of them.
async fn time_travel(
    conn: &mut PgConnection,
    user: Uuid,
    decade: Option<i32>,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    if let Some(decade) = decade {
        return of_decade(conn, user, decade, limit).await;
    }
    // Copies and files that cannot play fall out, so twice as many are enough.
    let enough = limit as i64 * 2;
    let mut decades: Vec<(i32, i64)> = sqlx::query_as(
        "WITH music AS MATERIALIZED (
             SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
             WHERE g.account_id=$1 AND l.kind='music' AND l.removed_at IS NULL
         ), years AS (
             SELECT min(y.first) AS first,max(y.last) AS last FROM music m CROSS JOIN LATERAL (
                 SELECT (SELECT year FROM entities WHERE library_id=m.library_id AND kind=k.kind AND available
                             AND year BETWEEN 1000 AND 9999 ORDER BY year LIMIT 1) AS first,
                        (SELECT year FROM entities WHERE library_id=m.library_id AND kind=k.kind AND available
                             AND year BETWEEN 1000 AND 9999 ORDER BY year DESC LIMIT 1) AS last
                 FROM (VALUES ('track'),('album')) k(kind)
             ) y
         ), counted AS (
             SELECT d.year,(SELECT count(*) FROM (
                 SELECT FROM music m CROSS JOIN LATERAL (
                     SELECT FROM entities WHERE library_id=m.library_id AND kind='track' AND available
                       AND year BETWEEN d.year AND d.year+9 LIMIT $2
                 ) t LIMIT $2
             ) x)+(SELECT count(*) FROM (
                 SELECT FROM music m JOIN entities a ON a.library_id=m.library_id AND a.kind='album'
                     AND a.available AND a.year BETWEEN d.year AND d.year+9
                 JOIN entities t ON t.parent_id=a.id AND t.kind='track' AND t.available AND t.year IS NULL
                 LIMIT $2
             ) x) AS songs
             FROM years,generate_series(years.first/10*10,years.last,10) d(year)
         ) SELECT year,songs FROM counted WHERE songs>0",
    )
    .bind(user)
    .bind(enough)
    .fetch_all(&mut *conn)
    .await?;
    decades.sort_by_cached_key(|(_, songs)| {
        (std::cmp::Reverse((*songs).min(enough)), OsRng.next_u32())
    });
    let mut best = Vec::new();
    for (decade, _) in decades.into_iter().take(JOURNEYS) {
        let queue = of_decade(conn, user, decade, limit).await?;
        if queue.len() > best.len() {
            best = queue;
        }
        if best.len() >= limit {
            break;
        }
    }
    Ok(best)
}

async fn of_decade(
    conn: &mut PgConnection,
    user: Uuid,
    decade: i32,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    // A song has the year of its album when it has none. Its own year wins.
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "WITH music AS MATERIALIZED (
             SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
             WHERE g.account_id=$1 AND l.kind='music' AND l.removed_at IS NULL
         ), songs AS (
             SELECT e.id FROM music m JOIN entities e ON e.library_id=m.library_id AND e.kind='track'
               AND e.available AND e.year BETWEEN $2 AND $2+9
             UNION ALL
             SELECT t.id FROM music m JOIN entities a ON a.library_id=m.library_id AND a.kind='album'
               AND a.available AND a.year BETWEEN $2 AND $2+9
             JOIN entities t ON t.parent_id=a.id AND t.kind='track' AND t.available AND t.year IS NULL
         ) SELECT id FROM songs ORDER BY uuid_hash_extended(id,$3) LIMIT $4",
    )
    .bind(user)
    .bind(decade)
    .bind(draw::chance() as i64)
    .bind(DRAWN as i64)
    .fetch_all(&mut *conn)
    .await?;
    let eligible = mixes::tracks(conn, user, &ids).await?;
    Ok(mixes::sample_queue(eligible, limit, false))
}

async fn random_albums(
    conn: &mut PgConnection,
    user: Uuid,
    limit: usize,
) -> Result<Vec<Uuid>, ApiError> {
    let albums = draw::titles(conn, user, "album", 128, draw::chance()).await?;
    let groups: Vec<Vec<Uuid>> = sqlx::query_scalar(
        "WITH shuffled AS MATERIALIZED (
             SELECT id, random() AS position FROM unnest($1::uuid[]) a(id) ORDER BY position LIMIT 128
         ) SELECT ARRAY(SELECT track.id FROM (
                 SELECT t.id, t.sort_title FROM entities t WHERE t.parent_id = a.id AND t.kind = 'track'
                 ORDER BY t.id LIMIT $2 + 1
             ) track LEFT JOIN entity_specs m ON m.kind='track' AND m.id = track.id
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
