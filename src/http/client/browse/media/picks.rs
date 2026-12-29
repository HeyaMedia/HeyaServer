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
        if let (Some(artist), true) = (heard.artist, heard.plays > 0 && heard.taste > 0.0) {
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

/// The albums that tell an account's genres. Later plays weigh more, so those
/// behind them change nothing among the first five.
const TELLING: i64 = 1_000;

/// So many entries of a genre are drawn for a shelf. Some belong to films, or to
/// albums that are not here.
const DRAWN: i64 = 800;

/// One of the account's five favorite genres. An album has the genres on itself
/// and on its artist.
pub(super) async fn more_in_genre(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
) -> sqlx::Result<Option<Pick>> {
    fold_plays(pool, user).await?;
    let genres: Vec<String> = sqlx::query_scalar(
        "WITH albums AS MATERIALIZED (
            SELECT album.id,album.parent_id,h.taste FROM (
                SELECT album_id,taste FROM account_album_plays
                WHERE account_id=$1 AND plays>0 AND album_id NOT IN (SELECT unlearned_albums($1))
                ORDER BY taste DESC,album_id LIMIT $3) h
            CROSS JOIN LATERAL (SELECT b.id,b.parent_id FROM entities b
                WHERE b.id=h.album_id AND b.available AND b.library_id=ANY($2) OFFSET 0) album
         ), played AS (
            -- An artist's genres count once for each played album, so its taste
            -- is summed first and they are looked up once.
            SELECT id,taste AS n FROM albums
            UNION ALL
            SELECT parent_id,sum(taste) FROM albums WHERE parent_id IS NOT NULL GROUP BY 1
         ), top AS (
            -- Sum first: the names are few, the albums that have them are many.
            SELECT g.value FROM (
                SELECT g.value,sum(played.n) AS n FROM played
                -- The length lets the small index of genres answer alone.
                JOIN entity_fields g ON g.field_type='detail' AND g.entity_id=played.id AND g.key='genre'
                    AND octet_length(g.value)<=2500
                GROUP BY g.value OFFSET 0
            ) g
            -- Listeners also file years and decades as genres.
            WHERE g.value !~ '^[0-9]+s?$'
              AND g.value NOT IN ('unknown','misc','miscellaneous','other','seen live')
            ORDER BY g.n DESC,g.value LIMIT 5
         ) SELECT value FROM top ORDER BY hashtextextended(value,$4)",
    )
    .bind(user)
    .bind(libs)
    .bind(TELLING)
    .bind(today() as i64)
    .fetch_all(pool)
    .await?;
    for genre in genres {
        // Drawn from the genre's own entries: a common one has tens of
        // thousands, but only the drawn ones are looked up. An artist gives
        // three albums before any gives more.
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "WITH drawn AS MATERIALIZED (
                SELECT entity_id FROM entity_fields
                WHERE field_type='detail' AND key='genre' AND octet_length(value)<=2500 AND value=$1
                ORDER BY uuid_hash_extended(entity_id,$3) LIMIT $5
             ), found AS (
                SELECT a.id,1::bigint AS place FROM drawn CROSS JOIN LATERAL (
                    SELECT b.id FROM entities b WHERE b.id=drawn.entity_id
                        AND b.kind='album' AND b.available AND b.library_id=ANY($2) OFFSET 0) a
                UNION ALL
                SELECT a.id,a.place FROM drawn CROSS JOIN LATERAL (
                    SELECT b.id,row_number() OVER (ORDER BY uuid_hash_extended(b.id,$3)) AS place
                    FROM entities b WHERE b.parent_id=drawn.entity_id
                        AND b.kind='album' AND b.available AND b.library_id=ANY($2)) a
             ) SELECT id FROM found GROUP BY id
               ORDER BY min(place)>3,uuid_hash_extended(id,$3) LIMIT $4",
        )
        .bind(&genre)
        .bind(libs)
        .bind(today() as i64)
        .bind(MOST)
        .bind(DRAWN)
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
        .filter(|heard| heard.plays > 0 && heard.taste > 0.0)
        .map(|heard| (heard.album, heard.taste))
        .unzip();
    sqlx::query("SELECT album_labels_fold()")
        .execute(pool)
        .await?;
    let row: Option<(String, Vec<Uuid>)> = sqlx::query_as(
        "WITH wanted AS (
            SELECT l.label,sum(h.taste) AS n
            FROM unnest($1::uuid[],$6::float8[]) AS h(album_id,taste)
            JOIN entity_facets l ON l.facet='label' AND l.entity_id=h.album_id AND l.main
            WHERE l.label<>'[no label]'
            GROUP BY l.label ORDER BY n DESC,l.label LIMIT 40
         ), sized AS (
            -- The labels come in order, so the test ends with the tenth that
            -- passes.
            SELECT wanted.n,wanted.label FROM wanted
            WHERE (SELECT count(*) FROM (
                SELECT FROM entity_facets l
                JOIN entities album ON l.facet='label' AND album.id=l.entity_id AND album.available
                    AND album.library_id=ANY($2)
                WHERE l.label=wanted.label LIMIT $4) enough)>=$4
            ORDER BY wanted.n DESC,wanted.label LIMIT 10
         ), picked AS (
            SELECT label FROM sized
            ORDER BY hashtextextended(label,$3) LIMIT 1
         ) SELECT min(own.name),(array_agg(own.id ORDER BY own.year DESC NULLS LAST,own.id))[1:$5]
         FROM (
            SELECT album.id,album.year,l.name FROM picked
            JOIN entity_facets l ON l.facet='label' AND l.label=picked.label
            JOIN entities album ON album.id=l.entity_id AND album.kind='album'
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
