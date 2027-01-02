//! The empty search page in one request: a wide picture, tiles to browse by and
//! a few rows of cards. Nothing is kept: what changes with the day follows from
//! a hash of the account and the day.

use std::collections::{HashMap, HashSet};

use super::*;

/// Tiles in a section.
const TILES: i64 = 6;
/// The fewest items behind a tile.
const FEWEST: i64 = 5;
/// The fewest cards in a row.
const ROW: usize = 4;
/// Cards in a row.
const CARDS: i64 = 12;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SearchStart")]
pub(super) struct Start {
    /// A film, series or artist with a wide picture, another one each day.
    backdrop: Option<Backdrop>,
    tiles: Vec<Tile>,
    rows: Vec<Row>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SearchStartBackdrop")]
struct Backdrop {
    item_id: Uuid,
    title: String,
    image_url: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SearchStartTile")]
struct Tile {
    /// movie, tv, anime, music, book or radio.
    section: String,
    /// genre, or country for radio.
    kind: &'static str,
    /// What the browse or station filter takes.
    value: String,
    label: String,
    count: i64,
    #[serde(serialize_with = "::server::http::client::cover_address")]
    image_url: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SearchStartRow")]
struct Row {
    /// unwatched, not_heard or person.
    id: &'static str,
    /// The person of a `person` row.
    title_item: Option<Named>,
    items: Vec<Item>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SearchStartName")]
struct Named {
    id: Uuid,
    title: String,
}

#[derive(sqlx::FromRow)]
struct Genre {
    library_kind: String,
    genre: String,
    items: i64,
}

/// The section that the libraries of a kind are shown in.
fn section(library_kind: &str) -> &'static str {
    match library_kind {
        "movies" => "movie",
        "music_videos" => "music_video",
        "tv" => "tv",
        "anime" => "anime",
        "music" => "music",
        _ => "book",
    }
}

/// Whether a row of `entities` or the genre rows of `library_deltas` is what a library of this kind
/// is browsed by.
macro_rules! browsed {
    ($kind:literal) => {
        concat!(
            "((l.kind='movies' AND ",
            $kind,
            "='movie') OR (l.kind='tv' AND ",
            $kind,
            "='series')
              OR (l.kind='anime' AND ",
            $kind,
            " IN ('series','movie'))
              OR (l.kind='music' AND ",
            $kind,
            "='album')
              OR (l.kind='books' AND ",
            $kind,
            " IN ('book','audiobook')))"
        )
    };
}

/// The largest genres of each section.
async fn genres(pool: &PgPool, libs: &[Uuid], age: crate::rights::Age) -> sqlx::Result<Vec<Genre>> {
    let mut sql = QueryBuilder::new("WITH counted AS (SELECT l.kind AS library_kind,");
    // The stored counts know nothing of an age limit.
    if age.max_age.is_none() {
        sql.push(concat!(
            "g.genre,sum(g.items)::bigint AS items
             FROM library_deltas g JOIN libraries l ON g.measure='genre' AND l.id=g.library_id
             WHERE ",
            browsed!("g.kind"),
            " AND g.library_id=ANY("
        ))
        .push_bind(libs)
        .push(")");
    } else {
        sql.push(concat!(
            "d.value AS genre,count(*) AS items
             FROM libraries l JOIN entities b ON b.library_id=l.id AND b.available
             JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=b.id AND d.key='genre'
                 AND octet_length(d.value)<=2500
             WHERE ",
            browsed!("b.kind"),
            " AND l.id=ANY("
        ))
        .push_bind(libs)
        .push(")")
        .push(age.condition("b"));
    }
    sql.push(
        " GROUP BY 1,2)
         SELECT library_kind,genre,items FROM (
             SELECT *,row_number() OVER (PARTITION BY library_kind ORDER BY items DESC,genre) AS place
             FROM counted WHERE items>=",
    )
    .push_bind(FEWEST)
    .push(") ranked WHERE place<=")
    .push_bind(TILES)
    .push(" ORDER BY library_kind,items DESC,genre");
    sql.build_query_as().fetch_all(pool).await
}

/// A few items of each tile's genre to take its picture from, in the order of
/// the tiles.
async fn faces(
    pool: &PgPool,
    libs: &[Uuid],
    age: crate::rights::Age,
    genres: &[Genre],
    seed: i64,
) -> sqlx::Result<Vec<Vec<Uuid>>> {
    let mut sql = QueryBuilder::new(
        "SELECT ARRAY(SELECT x.id FROM (
             SELECT b.id FROM entity_fields d
             JOIN entities b ON d.field_type='detail' AND b.id=d.entity_id AND b.available
             JOIN libraries l ON l.id=b.library_id AND l.kind=t.library_kind
             WHERE d.key='genre' AND octet_length(d.value)<=2500 AND d.value=t.genre
               AND ",
    );
    sql.push(browsed!("b.kind"))
        .push(" AND l.id=ANY(")
        .push_bind(libs)
        .push(")")
        .push(age.condition("b"))
        .push(" LIMIT 60) x ORDER BY hashtextextended(x.id::text,")
        .push_bind(seed)
        .push(") LIMIT 4) FROM unnest(")
        .push_bind(genres.iter().map(|g| &g.library_kind).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(genres.iter().map(|g| &g.genre).collect::<Vec<_>>())
        .push("::text[]) WITH ORDINALITY t(library_kind,genre,place) ORDER BY t.place");
    sql.build_query_scalar().fetch_all(pool).await
}

/// The countries with most stations, each with the logo of its most played one.
async fn countries(pool: &PgPool) -> sqlx::Result<Vec<(String, String, i64, Option<String>)>> {
    sqlx::query_as(
        "SELECT c.country,c.name,c.stations,
             (SELECT CASE WHEN s.homepage IS NULL THEN s.image_url ELSE 'station:'||s.id END
              FROM radio_catalog s
              WHERE s.working AND s.same_as IS NULL AND s.country=c.country
                AND s.image_url IS NOT NULL
              ORDER BY s.clicks DESC,s.votes DESC,s.id LIMIT 1)
         FROM (SELECT country,coalesce(max(country_name),country) AS name,count(*) AS stations
               FROM radio_catalog WHERE working AND same_as IS NULL AND country<>''
               GROUP BY country HAVING count(*)>=$1
               ORDER BY stations DESC,country LIMIT $2) c
         ORDER BY c.stations DESC,c.country",
    )
    .bind(FEWEST)
    .bind(TILES)
    .fetch_all(pool)
    .await
}

/// The best rated films and shows of each library, those of them that the hash
/// puts first. With `unbegun`, only what the account has not begun.
async fn rated(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    age: crate::rights::Age,
    hidden: &[Uuid],
    seed: i64,
    unbegun: bool,
) -> sqlx::Result<Vec<Uuid>> {
    let mut sql = QueryBuilder::new("WITH begun AS (");
    sql.push(
        "SELECT coalesce(season.parent_id,p.title) AS id FROM (
             -- One row for a season, not one for each episode.
             SELECT DISTINCT p.season_id,CASE WHEN p.season_id IS NULL THEN p.entity_id END AS title
             FROM account_items p
             WHERE p.position_unit IS NOT NULL AND NOT p.of_song AND (p.finished OR p.position>0) AND ",
    )
    .push_bind(unbegun)
    .push(" AND p.account_id=")
    .push_bind(user)
    .push(
        ") p LEFT JOIN entities season ON season.id=p.season_id) SELECT x.id FROM libraries l CROSS JOIN unnest(ARRAY['movie','series']) k(kind)
         CROSS JOIN LATERAL (
             SELECT b.id FROM entities b
             WHERE b.library_id=l.id AND b.kind=k.kind AND b.available AND b.rating IS NOT NULL",
    )
    .push(age.condition("b"))
    .push(" AND b.id NOT IN (SELECT unnest(")
    .push_bind(hidden)
    .push(
        "::uuid[]))
             ORDER BY b.rating DESC NULLS LAST,b.id LIMIT 100) x
         WHERE l.id=ANY(",
    )
    .push_bind(libs)
    .push(
        ") AND NOT EXISTS (SELECT FROM begun WHERE begun.id=x.id)
         ORDER BY hashtextextended(x.id::text,",
    )
    .push_bind(seed)
    .push(") LIMIT ")
    .push_bind(CARDS);
    sql.build_query_scalar().fetch_all(pool).await
}

/// Albums that the account has played, but not for half a year.
async fn not_heard(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    age: crate::rights::Age,
    hidden: &[Uuid],
    seed: i64,
) -> sqlx::Result<Vec<Uuid>> {
    media::fold_plays(pool, user).await?;
    // The albums in the day's order, asked one by one until the row is full.
    let mut sql = QueryBuilder::new(
        "SELECT heard.id FROM (
             SELECT h.album_id AS id FROM account_album_plays h
             WHERE h.plays>0 AND h.last_played_at<now()-interval '6 months' AND h.account_id=",
    );
    sql.push_bind(user)
        .push(" AND h.album_id NOT IN (SELECT unnest(")
        .push_bind(hidden)
        .push("::uuid[])) ORDER BY hashtextextended(h.album_id::text,")
        .push_bind(seed)
        .push(
            ") OFFSET 0) heard
             CROSS JOIN LATERAL (SELECT FROM entities b
                 WHERE b.id=heard.id AND b.kind='album' AND b.available AND b.library_id=ANY(",
        )
        .push_bind(libs)
        .push(")")
        .push(age.condition("b"))
        .push(" OFFSET 0) b LIMIT ")
        .push_bind(CARDS);
    sql.build_query_scalar().fetch_all(pool).await
}

/// Somebody who acts in many films here, and some of those films.
async fn person(
    pool: &PgPool,
    libs: &[Uuid],
    age: crate::rights::Age,
    hidden: &[Uuid],
    seed: i64,
) -> sqlx::Result<Option<(Uuid, String, Vec<Uuid>)>> {
    let mut sql = QueryBuilder::new(
        "WITH seen AS MATERIALIZED (
             SELECT DISTINCT c.person_id,c.entity_id FROM entities b
             JOIN item_credits c ON c.credit_type='person' AND c.entity_id=b.id AND c.role='cast'
             WHERE b.kind='movie' AND b.available AND b.library_id=ANY(",
    );
    sql.push_bind(libs)
        .push(")")
        .push(age.condition("b"))
        .push(" AND b.id NOT IN (SELECT unnest(")
        .push_bind(hidden)
        .push(
            "::uuid[]))
         ), chosen AS (
             SELECT person_id FROM seen GROUP BY 1 HAVING count(*)>=8
             ORDER BY hashtextextended(person_id::text,",
        )
        .push_bind(seed)
        .push(
            ") LIMIT 1
         ) SELECT p.id,p.name,ARRAY(SELECT s.entity_id FROM seen s WHERE s.person_id=p.id
             ORDER BY hashtextextended(s.entity_id::text,",
        )
        .push_bind(seed)
        .push(") LIMIT ")
        .push_bind(2 * CARDS)
        .push(") FROM chosen JOIN people p ON p.id=chosen.person_id");
    sql.build_query_as().fetch_optional(pool).await
}

/// Artists to try for the wide picture.
async fn artists(
    pool: &PgPool,
    libs: &[Uuid],
    age: crate::rights::Age,
    hidden: &[Uuid],
    seed: i64,
) -> sqlx::Result<Vec<Uuid>> {
    let mut sql = QueryBuilder::new(
        "SELECT b.id FROM entities b WHERE b.kind='artist' AND b.available AND b.library_id=ANY(",
    );
    sql.push_bind(libs)
        .push(")")
        .push(age.condition("b"))
        .push(" AND b.id NOT IN (SELECT unnest(")
        .push_bind(hidden)
        .push("::uuid[])) ORDER BY hashtextextended(b.id::text,")
        .push_bind(seed)
        .push(") LIMIT 6");
    sql.build_query_scalar().fetch_all(pool).await
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Start>, ApiError> {
    let user = session.user;
    let age = session.rights.age;
    let pool = &pool;
    let libs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT a.library_id FROM library_access a JOIN libraries l ON l.id=a.library_id
         WHERE a.account_id=$1 AND l.removed_at IS NULL",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let libs = &libs[..];
    let seed: i64 = sqlx::query_scalar("SELECT hashtextextended($1::text||current_date::text,0)")
        .bind(user)
        .fetch_one(pool)
        .await?;
    let request = Browse {
        age,
        ..Browse::default()
    };
    let copies = copies::Copies::load(pool, libs, &request).await?;
    let hidden = copies.hidden();
    let tiles = async {
        let genres = genres(pool, libs, age).await?;
        let faces = faces(pool, libs, age, &genres, seed).await?;
        Ok::<_, sqlx::Error>((genres, faces))
    };
    let ((genres, faces), countries, unwatched, not_heard, person, wide, artists) = tokio::try_join!(
        tiles,
        countries(pool),
        rated(pool, user, libs, age, hidden, seed, true),
        not_heard(pool, user, libs, age, hidden, seed),
        person(pool, libs, age, hidden, seed),
        rated(pool, user, libs, age, hidden, !seed, false),
        artists(pool, libs, age, hidden, !seed),
    )?;

    // Every card and picture comes from one hydration, as a browse page's do.
    let mut page = Page::default();
    for (at, ids) in faces.into_iter().enumerate() {
        page.put(&format!("tile{at}"), ids);
    }
    // Films, shows and artists in turn, so that neither always comes first.
    let mut wide: Vec<_> = wide.into_iter().take(6).chain(artists).collect();
    wide.sort_by_key(|id| id.as_u128() as u64 ^ seed as u64);
    page.put("backdrop", wide);
    // A title is in one row only.
    let taken: HashSet<Uuid> = unwatched.iter().copied().collect();
    page.put("unwatched", unwatched);
    page.put("not_heard", not_heard);
    let person = person.map(|(id, name, mut films)| {
        films.retain(|film| !taken.contains(film));
        films.truncate(CARDS as usize);
        page.put("person", films);
        Named { id, title: name }
    });
    page.hydrate(pool, user, false, None, &copies).await?;
    let mut shelves = std::mem::take(&mut page.shelves);
    let mut cards: HashMap<Uuid, Item> = page.items.into_iter().map(|i| (i.id, i)).collect();

    let backdrop = shelves.remove("backdrop").and_then(|ids| {
        ids.iter().find_map(|id| {
            let card = cards.get(id)?;
            Some(Backdrop {
                item_id: card.id,
                title: card.title.clone(),
                image_url: card.display.picture("backdrop")?.clone(),
            })
        })
    });
    // No picture is shown twice.
    let mut used: HashSet<String> = backdrop.iter().map(|b| b.image_url.clone()).collect();
    let mut tiles: Vec<Tile> = genres
        .into_iter()
        .enumerate()
        .map(|(at, genre)| {
            let image_url = shelves
                .remove(&format!("tile{at}"))
                .into_iter()
                .flatten()
                .filter_map(|id| {
                    let card = cards.get(&id)?;
                    ["cover", "poster", "backdrop"]
                        .iter()
                        .find_map(|slot| card.display.picture(slot))
                })
                .find(|url| !used.contains(*url))
                .cloned();
            used.extend(image_url.clone());
            Tile {
                section: section(&genre.library_kind).into(),
                kind: "genre",
                label: genre.genre.clone(),
                value: genre.genre,
                count: genre.items,
                image_url,
            }
        })
        .collect();
    tiles.extend(
        countries
            .into_iter()
            .map(|(code, name, stations, logo)| Tile {
                section: "radio".into(),
                kind: "country",
                value: code,
                label: name,
                count: stations,
                image_url: logo.filter(|url| used.insert(url.clone())),
            }),
    );

    let mut rows = Vec::new();
    let mut person = person;
    for id in ["unwatched", "not_heard", "person"] {
        let items: Vec<_> = shelves
            .remove(id)
            .into_iter()
            .flatten()
            .filter_map(|id| cards.remove(&id))
            .collect();
        if items.len() >= ROW {
            rows.push(Row {
                id,
                title_item: if id == "person" { person.take() } else { None },
                items,
            });
        }
    }
    Ok(Json(Start {
        backdrop,
        tiles,
        rows,
    }))
}
