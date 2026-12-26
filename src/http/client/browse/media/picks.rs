//! Album shelves with a subject: last month's favorites, and one artist, genre
//! and record label a day, drawn from what the account plays.
use super::*;
use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

/// The most albums one of these shelves holds.
const MOST: i64 = 100;
#[derive(Clone)]
pub(in super::super) struct Pick {
    pub title: Heading,
    pub ids: Vec<Uuid>,
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs() / 86_400)
}

/// The albums of last month that the account played most. A new account without
/// enough of them gets the current month.
pub(super) async fn most_played(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
) -> sqlx::Result<Option<Pick>> {
    for back in [1i32, 0] {
        let (month, number, year, ids): (String, i64, i64, Vec<Uuid>) = sqlx::query_as(
            "WITH span AS (
                SELECT date_trunc('month',now() AT TIME ZONE 'UTC')-make_interval(months=>$3) AS start
             ), albums AS (
                SELECT album.id,count(*) AS n FROM span
                JOIN play_events e ON e.account_id=$1
                    AND e.started_at>=span.start AT TIME ZONE 'UTC'
                    AND e.started_at<(span.start+interval '1 month') AT TIME ZONE 'UTC'
                JOIN entities track ON track.id=e.entity_id AND track.available AND track.kind='track'
                JOIN entities album ON album.id=track.parent_id AND album.available
                JOIN entities artist ON artist.id=album.parent_id AND artist.available
                WHERE track.library_id=ANY($2)
                GROUP BY album.id
             ) SELECT to_char(span.start,'FMMonth'),extract(month FROM span.start)::bigint,
                 extract(year FROM span.start)::bigint,
                 ARRAY(SELECT id FROM albums ORDER BY n DESC,id LIMIT $4) FROM span",
        )
        .bind(user)
        .bind(libs)
        .bind(back)
        .bind(MOST)
        .fetch_one(pool)
        .await?;
        if ids.len() as i64 >= HISTORY_MIN {
            return Ok(Some(Pick {
                title: Heading {
                    title: format!("Most played in {month}").into(),
                    say: Some(Say {
                        code: "most_played_in_month",
                        values: [("month", number.into()), ("year", year.into())].into(),
                    }),
                },
                ids,
            }));
        }
    }
    Ok(None)
}

/// One of the ten most played artists with enough albums, a different one each day.
pub(super) async fn more_by(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
) -> sqlx::Result<Option<Pick>> {
    let mut taste = HashMap::new();
    for heard in listened(pool, user, libs, copies).await?.iter() {
        if let (Some(artist), true) = (heard.artist, heard.plays > 0) {
            *taste.entry(artist).or_insert(0.0) += heard.taste;
        }
    }
    let (artists, taste): (Vec<Uuid>, Vec<f64>) = taste.into_iter().unzip();
    let row: Option<(String, Vec<Uuid>)> = sqlx::query_as(
        "WITH played AS (
            SELECT * FROM unnest($1::uuid[],$6::float8[]) AS p(id,n)
         ), top AS (
            -- The artists in their order, each tried until ten have enough
            -- albums. A nested loop keeps the order of its outer rows.
            SELECT artist.id,artist.name
            FROM (SELECT id,n FROM played ORDER BY n DESC,id OFFSET 0) played
            CROSS JOIN LATERAL (
                SELECT a.id,a.display_title AS name FROM entities a
                WHERE a.id=played.id AND a.available AND a.kind='artist'
                    AND (SELECT count(*) FROM (
                        SELECT 1 FROM entities b WHERE b.parent_id=a.id AND b.kind='album'
                            AND b.available AND b.library_id=ANY($2) LIMIT $4) enough)>=$4
                OFFSET 0
            ) artist
            LIMIT 10
         ), chosen AS (
            SELECT id,name FROM top ORDER BY hashtextextended(id::text,$3) LIMIT 1
         ) SELECT name,ARRAY(SELECT a.id FROM entities a
              WHERE a.parent_id=chosen.id AND a.kind='album' AND a.available
                AND a.library_id=ANY($2)
              ORDER BY a.release_date DESC NULLS LAST,a.year DESC NULLS LAST,a.id LIMIT $5)
           FROM chosen",
    )
    .bind(artists)
    .bind(libs)
    .bind(today() as i64)
    .bind(HISTORY_MIN)
    .bind(MOST)
    .bind(taste)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(name, ids)| Pick {
        title: Heading::one(
            format!("More by {name}"),
            "more_by_artist",
            "artist",
            &*name,
        ),
        ids,
    }))
}

/// Up to this many albums and artists under a genre, its albums are found from
/// those entries. Each costs some ten blocks, while asking the albums in turn
/// costs a few thousand for a common genre and all of them for a rare one.
const RARE_GENRE: i64 = 400;

/// One of the account's five favorite genres. An album has the genres on itself
/// and on its artist.
pub(super) async fn more_in_genre(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
) -> sqlx::Result<Option<Pick>> {
    let heard = listened(pool, user, libs, copies).await?;
    // An artist's genres count once for each played album, so its taste is
    // summed first and they are looked up once.
    let mut taste = HashMap::new();
    for heard in heard.iter().filter(|heard| heard.plays > 0) {
        for id in [Some(heard.album), heard.artist].into_iter().flatten() {
            *taste.entry(id).or_insert(0.0) += heard.taste;
        }
    }
    let (ids, taste): (Vec<Uuid>, Vec<f64>) = taste.into_iter().unzip();
    let mut genres: Vec<String> = sqlx::query_scalar(
        "WITH played AS (
            SELECT * FROM unnest($1::uuid[],$2::float8[]) AS p(id,n)
         ), top AS (
            -- Sum first: the names are few, the albums that have them are many.
            SELECT g.value FROM (
                SELECT g.value,sum(played.n) AS n FROM played
                -- The length lets the small index of genres answer alone.
                JOIN entities_details g ON g.entity_id=played.id AND g.key='genre'
                    AND octet_length(g.value)<=2500
                GROUP BY g.value OFFSET 0
            ) g
            -- Listeners also file years and decades as genres.
            WHERE g.value !~ '^[0-9]+s?$'
              AND g.value NOT IN ('unknown','misc','miscellaneous','other','seen live')
            ORDER BY g.n DESC,g.value LIMIT 5
         ) SELECT value FROM top ORDER BY hashtextextended(value,$3)",
    )
    .bind(ids)
    .bind(taste)
    .bind(today() as i64)
    .fetch_all(pool)
    .await?;
    for genre in genres.drain(..) {
        let tagged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT FROM entities_details
             WHERE key='genre' AND octet_length(value)<=2500 AND value=$1 LIMIT $2) x",
        )
        .bind(&genre)
        .bind(RARE_GENRE + 1)
        .fetch_one(pool)
        .await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(if tagged <= RARE_GENRE {
            // From the genre's own entries to their albums.
            "WITH g AS MATERIALIZED (
                SELECT entity_id FROM entities_details
                WHERE key='genre' AND octet_length(value)<=2500 AND value=$1
             )
             SELECT a.id FROM entities a
             WHERE a.id IN (
                    SELECT entity_id FROM g
                    UNION ALL
                    SELECT b.id FROM g JOIN entities b
                        ON b.parent_id=g.entity_id AND b.kind='album')
                AND a.kind='album' AND a.available AND a.library_id=ANY($2)
             ORDER BY hashtextextended(a.id::text,$3) LIMIT $4"
        } else {
            // The albums in the day's order, asked one by one until the shelf
            // is full. A genre that much is filed under is soon found.
            "SELECT x.id FROM (
                SELECT a.id,a.parent_id FROM entities a
                WHERE a.kind='album' AND a.available AND a.library_id=ANY($2)
                ORDER BY hashtextextended(a.id::text,$3) OFFSET 0
             ) x CROSS JOIN LATERAL (
                SELECT FROM entities_details d
                WHERE d.entity_id IN (x.id,x.parent_id) AND d.key='genre'
                    AND octet_length(d.value)<=2500 AND d.value=$1
                LIMIT 1
             ) tagged LIMIT $4"
        })
        .bind(&genre)
        .bind(libs)
        .bind(today() as i64)
        .bind(MOST)
        .fetch_all(pool)
        .await?;
        if ids.len() as i64 >= HISTORY_MIN {
            return Ok(Some(Pick {
                title: Heading::one(
                    format!("More in {genre}"),
                    "more_in_genre",
                    "genre",
                    &*genre,
                ),
                ids,
            }));
        }
    }
    Ok(None)
}

/// One label of the account's most played albums that has enough albums. An
/// album belongs to a label that one of its files names.
pub(super) async fn more_from_label(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
) -> sqlx::Result<Option<Pick>> {
    // The albums the history read found, so no album is looked up again.
    let heard = listened(pool, user, libs, copies).await?;
    let (played, taste): (Vec<Uuid>, Vec<f64>) = heard
        .iter()
        .filter(|heard| heard.plays > 0)
        .map(|heard| (heard.album, heard.taste))
        .unzip();
    sqlx::query("SELECT album_labels_fold()")
        .execute(pool)
        .await?;
    let row: Option<(String, Vec<Uuid>)> = sqlx::query_as(
        "WITH wanted AS (
            SELECT l.label,sum(h.taste) AS n
            FROM unnest($1::uuid[],$6::float8[]) AS h(album_id,taste)
            JOIN album_labels l ON l.album_id=h.album_id AND l.main
            WHERE l.label<>'[no label]'
            GROUP BY l.label ORDER BY n DESC,l.label LIMIT 40
         ), sized AS (
            -- The labels come in order, so the test ends with the tenth that
            -- passes.
            SELECT wanted.n,wanted.label FROM wanted
            WHERE (SELECT count(*) FROM (
                SELECT FROM album_labels l
                JOIN entities album ON album.id=l.album_id AND album.available
                    AND album.library_id=ANY($2)
                WHERE l.label=wanted.label LIMIT $4) enough)>=$4
            ORDER BY wanted.n DESC,wanted.label LIMIT 10
         ), picked AS (
            SELECT label FROM sized
            ORDER BY hashtextextended(label,$3) LIMIT 1
         ) SELECT min(own.name),(array_agg(own.id ORDER BY own.year DESC NULLS LAST,own.id))[1:$5]
         FROM (
            SELECT album.id,album.year,l.name FROM picked
            JOIN album_labels l ON l.label=picked.label
            JOIN entities album ON album.id=l.album_id AND album.kind='album'
                AND album.available AND album.library_id=ANY($2)
            JOIN entities artist ON artist.id=album.parent_id AND artist.available
         ) own HAVING count(*)>=$4",
    )
    .bind(played)
    .bind(libs)
    .bind(today() as i64)
    .bind(HISTORY_MIN)
    .bind(MOST)
    .bind(taste)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(name, ids)| Pick {
        title: Heading::one(
            format!("More from {name}"),
            "more_from_label",
            "label",
            &*name,
        ),
        ids,
    }))
}
