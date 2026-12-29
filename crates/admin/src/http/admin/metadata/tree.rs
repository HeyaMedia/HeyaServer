//! What the metadata editor walks: the items of a library level by level, the
//! items of all levels that a search or filter names, and the way from the top
//! down to one item.

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sqlx::{Postgres, QueryBuilder};
use std::collections::HashMap;

/// Rows of one page.
const PAGE: usize = 100;
const MOST: usize = 500;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/metadata/tree",
            get_with(tree, |op| {
                admin(op, "adminMetadataTree")
                    .summary("List the items of a library, one level at a time")
                    .response::<200, Json<TreePage>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/metadata/search",
            get_with(search, |op| {
                admin(op, "adminMetadataSearch")
                    .summary("Find items of a library by name or state")
                    .description(
                        "With `q` the best fit comes first: the whole name, its beginning, \
                         the beginning of a word, then the rest; series, film and artist \
                         before season and album before episode and song. Without `q` the \
                         items come by kind and name. `total` is left out when counting \
                         takes more than 200 ms: show no count then.",
                    )
                    .response::<200, Json<FoundPage>>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/path",
            get_with(path, |op| {
                admin(op, "adminItemPath")
                    .summary("Name an item and the items above it")
                    .response::<200, Json<ItemPath>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
struct TreeQuery {
    /// List the items below this one. Without it, the top of the library:
    /// series, films, artists or books.
    parent: Option<Uuid>,
    /// The `next` of the page before.
    after: Option<String>,
    limit: Option<usize>,
}

/// The numbers that an item has. Each kind has its own.
#[derive(Serialize, JsonSchema, sqlx::FromRow, Clone)]
struct TreeNumber {
    #[serde(skip_serializing_if = "Option::is_none")]
    season: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episode: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disc: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    track: Option<i32>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct TreeRow {
    id: Uuid,
    kind: String,
    name: String,
    #[sqlx(flatten)]
    number: TreeNumber,
    year: Option<i32>,
    /// matched, review, searching, failed or none.
    state: String,
    /// A person changed a field or picture.
    edited: bool,
    /// No picture is known: the poster of a film, series or season (its own),
    /// the still of an episode, the portrait of an artist, the cover of an
    /// album. A picture whose address is known but that is not fetched yet is
    /// not missing. A song has no picture, so this is never true for one.
    missing_picture: bool,
    has_children: bool,
}

#[derive(Serialize, JsonSchema)]
struct TreePage {
    rows: Vec<TreeRow>,
    next: Option<String>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct PathStep {
    id: Uuid,
    kind: String,
    name: String,
    #[sqlx(flatten)]
    number: TreeNumber,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MetadataPath")]
struct ItemPath {
    library_id: Uuid,
    /// The top first and the item itself last.
    path: Vec<PathStep>,
    /// The item as the tree shows it, to redraw its row after a change.
    row: TreeRow,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FoundState {
    Matched,
    Review,
    Searching,
    Failed,
    None,
}

/// Without a filter, `q` is needed.
#[derive(Deserialize, JsonSchema)]
struct SearchQuery {
    /// A part of the name.
    q: Option<String>,
    /// series, season, episode, movie, artist, album, track or book.
    kind: Option<String>,
    state: Option<FoundState>,
    edited: Option<bool>,
    missing_picture: Option<bool>,
    after: Option<String>,
    limit: Option<usize>,
    /// Also answer how many items there are.
    #[serde(default)]
    count: bool,
}

#[derive(Serialize, JsonSchema)]
struct FoundRow {
    #[serde(flatten)]
    row: TreeRow,
    /// The items above it, the top first.
    under: Vec<PathStep>,
}

#[derive(Serialize, JsonSchema)]
struct FoundPage {
    rows: Vec<FoundRow>,
    next: Option<String>,
    /// Asked for with `count`, and left out when counting takes too long.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
}

/// Where a page ends: the keys of the order and the item.
type Cursor = (i64, i64, String, Uuid);

fn encode(keys: &impl Serialize) -> Option<String> {
    serde_json::to_vec(keys)
        .ok()
        .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
}

fn cursor<T: serde::de::DeserializeOwned>(after: Option<&str>) -> Result<Option<T>> {
    after
        .map(|text| {
            URL_SAFE_NO_PAD
                .decode(text)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .ok_or_else(invalid)
        })
        .transpose()
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}

/// The top of a library. It goes along the index of the sort titles.
const TOP: &str = "SELECT e.id,0::bigint,0::bigint,e.sort_title FROM entities e
    WHERE e.library_id=$1 AND e.available AND e.parent_id IS NULL
      AND e.kind=(SELECT CASE l.kind::text WHEN 'movies' THEN 'movie' WHEN 'music' THEN 'artist'
                      WHEN 'books' THEN 'book' ELSE 'series' END FROM libraries l WHERE l.id=$1)
      AND ($2::uuid IS NULL)
      AND ($3::text IS NULL OR (e.sort_title,e.id)>($3,$4))
    ORDER BY e.sort_title,e.id LIMIT $5";

/// Below an item: seasons, episodes and songs by their numbers, specials last,
/// and albums by year and title.
const BELOW: &str = "SELECT id,major,minor,title FROM (
        SELECT e.id,
            CASE e.kind WHEN 'season' THEN (coalesce(s.season_number,0)=0)::int
                 WHEN 'track' THEN coalesce(t.disc_number,1)
                 WHEN 'album' THEN coalesce(e.year,9999) ELSE 0 END::bigint AS major,
            CASE e.kind WHEN 'season' THEN coalesce(s.season_number,0)
                 WHEN 'episode' THEN coalesce(p.episode_number,1000000)
                 WHEN 'track' THEN coalesce(t.track_number,1000000) ELSE 0 END::bigint AS minor,
            e.sort_title AS title
        FROM entities e
        LEFT JOIN entity_specs s ON s.kind='season' AND s.id=e.id
        LEFT JOIN entity_specs p ON p.kind='episode' AND p.id=e.id
        LEFT JOIN entity_specs t ON t.kind='track' AND t.id=e.id
        WHERE e.parent_id=$2 AND e.library_id=$1 AND e.available
    ) c
    WHERE $3::text IS NULL OR (major,minor,title,id)>($6,$7,$3,$4)
    ORDER BY major,minor,title,id LIMIT $5";

/// Whether no picture is known for the item `e`.
macro_rules! missing_picture {
    () => {
        "e.kind<>'track'
          AND NOT EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id
              AND d.key=CASE e.kind WHEN 'artist' THEN 'artwork_portrait'
                  WHEN 'episode' THEN 'artwork_still' WHEN 'album' THEN 'artwork_cover'
                  WHEN 'book' THEN 'artwork_cover' ELSE 'artwork_poster' END)
          AND NOT EXISTS (SELECT FROM entity_fields o WHERE o.field_type='edit' AND o.entity_id=e.id
              AND o.key IN ('artwork_poster','artwork_still'))"
    };
}

/// Time that a count may take, in milliseconds.
const COUNT_WITHIN: &str = "SET LOCAL statement_timeout=200";

/// The items of `library` that pass, without an order or a limit.
fn passing(sql: &mut QueryBuilder<Postgres>, library: Uuid, query: &SearchQuery) {
    sql.push(" FROM entities e");
    match query.state {
        Some(FoundState::None) => {
            sql.push(" LEFT JOIN entity_metadata m ON m.entity_id=e.id");
        }
        Some(_) => {
            sql.push(" JOIN entity_metadata m ON m.entity_id=e.id");
        }
        None => {}
    }
    sql.push(" WHERE e.available AND e.library_id=")
        .push_bind(library);
    // Written out, so that the planner starts from the index of the open rows.
    if let Some(state) = &query.state {
        sql.push(match state {
            FoundState::Matched => " AND m.match_state='ready'",
            FoundState::Review => " AND m.match_state='needs_review'",
            FoundState::Searching => " AND m.match_state IN ('queued','pending')",
            FoundState::Failed => " AND m.match_state='failed'",
            FoundState::None => " AND coalesce(m.match_state,'no_match')='no_match'",
        });
    }
    if let Some(kind) = &query.kind {
        sql.push(" AND e.kind=").push_bind(kind.clone());
    }
    if let Some(q) = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        // What is typed is text, not a pattern.
        sql.push(r" AND e.search_title LIKE '%'||replace(replace(replace(heya_search_title(")
            .push_bind(q.to_owned())
            .push(r"),'\','\\'),'%','\%'),'_','\_')||'%'");
    }
    if let Some(edited) = query.edited {
        sql.push(if edited {
            " AND e.id IN"
        } else {
            " AND e.id NOT IN"
        })
        .push(" (SELECT entity_id FROM entity_fields WHERE field_type='edit')");
    }
    if let Some(missing) = query.missing_picture {
        sql.push(concat!(" AND (", missing_picture!(), ")="))
            .push_bind(missing);
    }
}

/// What a row shows, for the items of `$1` in its order.
const ROWS: &str = concat!(
    "SELECT e.id,e.kind,e.display_title AS name,
        coalesce(s.season_number,above.season_number) AS season,p.episode_number AS episode,
        t.disc_number AS disc,t.track_number AS track,e.year,
        CASE m.match_state WHEN 'ready' THEN 'matched' WHEN 'needs_review' THEN 'review'
             WHEN 'queued' THEN 'searching' WHEN 'pending' THEN 'searching'
             WHEN 'failed' THEN 'failed' ELSE 'none' END AS state,
        EXISTS (SELECT FROM entity_fields o WHERE o.field_type='edit' AND o.entity_id=e.id) AS edited,
        ",
    missing_picture!(),
    " AS missing_picture,
        EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id AND c.available) AS has_children
    FROM unnest($1::uuid[]) WITH ORDINALITY w(id,n)
    JOIN entities e ON e.id=w.id
    LEFT JOIN entity_metadata m ON m.entity_id=e.id
    LEFT JOIN entity_specs s ON s.kind='season' AND s.id=e.id
    LEFT JOIN entity_specs above ON above.kind='season' AND above.id=e.parent_id AND e.kind='episode'
    LEFT JOIN entity_specs p ON p.kind='episode' AND p.id=e.id
    LEFT JOIN entity_specs t ON t.kind='track' AND t.id=e.id
    ORDER BY w.n"
);

async fn tree(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id: library }): Path<Identity>,
    Query(query): Query<TreeQuery>,
) -> Result<Json<TreePage>> {
    if !editor.0.rights.admin && !editor.0.rights.libraries.contains(&library) {
        return Err(missing());
    }
    let after: Option<Cursor> = cursor(query.after.as_deref())?;
    let limit = query.limit.unwrap_or(PAGE).clamp(1, MOST);
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM libraries l WHERE l.id=$1 AND l.removed_at IS NULL
             AND ($2::uuid IS NULL
                  OR EXISTS (SELECT FROM entities e WHERE e.id=$2 AND e.library_id=$1)))",
    )
    .bind(library)
    .bind(query.parent)
    .fetch_one(&pool)
    .await?;
    if !known {
        return Err(missing());
    }
    let (major, minor, title, item) = after.map_or((None, None, None, None), |c| {
        (Some(c.0), Some(c.1), Some(c.2), Some(c.3))
    });
    let sql = if query.parent.is_some() { BELOW } else { TOP };
    let mut statement = sqlx::query_as::<_, (Uuid, i64, i64, String)>(sql)
        .bind(library)
        .bind(query.parent)
        .bind(title)
        .bind(item)
        // One more tells whether a page follows.
        .bind(limit as i64 + 1);
    if query.parent.is_some() {
        statement = statement.bind(major).bind(minor);
    }
    let mut found = statement.fetch_all(&pool).await?;
    let more = found.len() > limit;
    found.truncate(limit);
    let next = found
        .last()
        .filter(|_| more)
        .and_then(|last| encode(&(last.1, last.2, &last.3, last.0)));
    let rows = sqlx::query_as(ROWS)
        .bind(found.iter().map(|row| row.0).collect::<Vec<_>>())
        .fetch_all(&pool)
        .await?;
    Ok(Json(TreePage { rows, next }))
}

async fn search(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id: library }): Path<Identity>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<FoundPage>> {
    if !editor.0.rights.admin && !editor.0.rights.libraries.contains(&library) {
        return Err(missing());
    }
    let named = query.q.as_deref().is_some_and(|q| !q.trim().is_empty());
    let filtered =
        query.state.is_some() || query.edited.is_some() || query.missing_picture.is_some();
    if !(named || filtered) || query.q.as_ref().is_some_and(|q| q.len() > 256) {
        return Err(invalid());
    }
    let limit = query.limit.unwrap_or(PAGE).clamp(1, MOST);
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM libraries WHERE id=$1 AND removed_at IS NULL)",
    )
    .bind(library)
    .fetch_one(&pool)
    .await?;
    if !known {
        return Err(missing());
    }
    let (ids, next) = match query.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => by_name(&pool, library, &query, q, limit).await?,
        None => by_kind(&pool, library, &query, limit).await?,
    };
    let rows: Vec<TreeRow> = sqlx::query_as(ROWS).bind(&ids).fetch_all(&pool).await?;
    let mut under = above(&pool, &ids).await?;
    let rows = rows
        .into_iter()
        .map(|row| FoundRow {
            under: under.remove(&row.id).unwrap_or_default(),
            row,
        })
        .collect();
    let mut total = None;
    if query.count {
        let mut tx = pool.begin().await?;
        sqlx::query(COUNT_WITHIN).execute(&mut *tx).await?;
        let mut sql = QueryBuilder::new("SELECT count(*)");
        passing(&mut sql, library, &query);
        total = sql.build_query_scalar().fetch_one(&mut *tx).await.ok();
    }
    Ok(Json(FoundPage { rows, next, total }))
}

/// How well a name fits what is typed: the whole name, its beginning, the
/// beginning of a word, the rest. Then the level of the item: series, film and
/// artist before season and album before episode and song.
const FIT: &str = "SELECT e.id,
        CASE WHEN e.search_title=t.q THEN 0 WHEN starts_with(e.search_title,t.q) THEN 1
             WHEN position(' '||t.q in e.search_title)>0 THEN 2 ELSE 3 END AS fit,
        CASE e.kind WHEN 'season' THEN 1 WHEN 'album' THEN 1 WHEN 'episode' THEN 2
             WHEN 'track' THEN 2 ELSE 0 END AS level,
        e.sort_title";

/// One page of a search by name, the best fit first, and where it ends.
async fn by_name(
    pool: &PgPool,
    library: Uuid,
    query: &SearchQuery,
    q: &str,
    limit: usize,
) -> Result<(Vec<Uuid>, Option<String>)> {
    let after: Option<(i32, i32, String, Uuid)> = cursor(query.after.as_deref())?;
    let mut sql = QueryBuilder::new("SELECT id,fit,level,sort_title FROM (");
    sql.push(FIT);
    sql.push(" FROM (SELECT heya_search_title(")
        .push_bind(q.to_owned())
        .push(") AS q) t CROSS JOIN LATERAL (SELECT e.*");
    passing(&mut sql, library, query);
    sql.push(" OFFSET 0) e) f");
    if let Some((fit, level, title, id)) = &after {
        sql.push(" WHERE (fit,level,sort_title,id)>(")
            .push_bind(*fit)
            .push(",")
            .push_bind(*level)
            .push(",")
            .push_bind(title.clone())
            .push(",")
            .push_bind(*id)
            .push(")");
    }
    sql.push(" ORDER BY fit,level,sort_title,id LIMIT ")
        .push_bind(limit as i64 + 1);
    let mut found: Vec<(Uuid, i32, i32, String)> = sql.build_query_as().fetch_all(pool).await?;
    let more = found.len() > limit;
    found.truncate(limit);
    let next = found
        .last()
        .filter(|_| more)
        .and_then(|last| encode(&(last.1, last.2, &last.3, last.0)));
    Ok((found.into_iter().map(|row| row.0).collect(), next))
}

/// One page of a filter alone, by kind and name, and where it ends.
async fn by_kind(
    pool: &PgPool,
    library: Uuid,
    query: &SearchQuery,
    limit: usize,
) -> Result<(Vec<Uuid>, Option<String>)> {
    let after: Option<(String, String, Uuid)> = cursor(query.after.as_deref())?;
    let mut sql = QueryBuilder::new("SELECT e.id,e.kind,e.sort_title");
    passing(&mut sql, library, query);
    if let Some((kind, title, id)) = &after {
        sql.push(" AND (e.kind,e.sort_title,e.id)>(")
            .push_bind(kind.clone())
            .push(",")
            .push_bind(title.clone())
            .push(",")
            .push_bind(*id)
            .push(")");
    }
    sql.push(" ORDER BY e.kind,e.sort_title,e.id LIMIT ")
        .push_bind(limit as i64 + 1);
    let mut found: Vec<(Uuid, String, String)> = sql.build_query_as().fetch_all(pool).await?;
    let more = found.len() > limit;
    found.truncate(limit);
    let next = found
        .last()
        .filter(|_| more)
        .and_then(|last| encode(&(&last.1, &last.2, last.0)));
    Ok((found.into_iter().map(|row| row.0).collect(), next))
}

/// For each item of `ids`, the items above it, the top first. A parent that is
/// hidden is still named. One that is gone ends the way.
async fn above(pool: &PgPool, ids: &[Uuid]) -> Result<HashMap<Uuid, Vec<PathStep>>> {
    #[derive(sqlx::FromRow)]
    struct Step {
        item: Uuid,
        #[sqlx(flatten)]
        step: PathStep,
    }
    let steps: Vec<Step> = sqlx::query_as(
        "WITH RECURSIVE up(item,id,depth) AS (
             SELECT e.id,e.parent_id,1 FROM entities e WHERE e.id=ANY($1)
             UNION ALL
             SELECT up.item,e.parent_id,up.depth+1 FROM up JOIN entities e ON e.id=up.id
             WHERE up.depth<4
         )
         SELECT up.item,e.id,e.kind,e.display_title AS name,
             coalesce(s.season_number,above.season_number) AS season,p.episode_number AS episode,
             t.disc_number AS disc,t.track_number AS track
         FROM up JOIN entities e ON e.id=up.id
         LEFT JOIN entity_specs s ON s.kind='season' AND s.id=e.id
         LEFT JOIN entity_specs above ON above.kind='season' AND above.id=e.parent_id AND e.kind='episode'
         LEFT JOIN entity_specs p ON p.kind='episode' AND p.id=e.id
         LEFT JOIN entity_specs t ON t.kind='track' AND t.id=e.id
         ORDER BY up.item,up.depth DESC",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut ways = HashMap::<Uuid, Vec<PathStep>>::new();
    for step in steps {
        ways.entry(step.item).or_default().push(step.step);
    }
    Ok(ways)
}

async fn path(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ItemPath>> {
    editor.item(&pool, id).await?;
    let library_id: Uuid = sqlx::query_scalar("SELECT library_id FROM entities WHERE id=$1")
        .bind(id)
        .fetch_optional(&pool)
        .await?
        .ok_or_else(missing)?;
    let mut steps = above(&pool, &[id]).await?.remove(&id).unwrap_or_default();
    let row: TreeRow = sqlx::query_as(ROWS).bind(vec![id]).fetch_one(&pool).await?;
    steps.push(PathStep {
        id,
        kind: row.kind.clone(),
        name: row.name.clone(),
        number: row.number.clone(),
    });
    Ok(Json(ItemPath {
        library_id,
        path: steps,
        row,
    }))
}
