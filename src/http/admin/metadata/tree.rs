//! What the metadata editor walks: the items of a library level by level, and
//! the way from the top down to one item.

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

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
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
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
struct ItemPath {
    library_id: Uuid,
    /// The top first and the item itself last.
    path: Vec<PathStep>,
    /// The item as the tree shows it, to redraw its row after a change.
    row: TreeRow,
}

/// Where a page ends: the keys of the order and the item.
type Cursor = (i64, i64, String, Uuid);

fn cursor(after: Option<&str>) -> Result<Option<Cursor>> {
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
        LEFT JOIN tv_seasons s ON s.id=e.id
        LEFT JOIN tv_episodes p ON p.id=e.id
        LEFT JOIN music_tracks t ON t.id=e.id
        WHERE e.parent_id=$2 AND e.library_id=$1 AND e.available
    ) c
    WHERE $3::text IS NULL OR (major,minor,title,id)>($6,$7,$3,$4)
    ORDER BY major,minor,title,id LIMIT $5";

/// What a row shows, for the items of `$1` in its order.
const ROWS: &str = "SELECT e.id,e.kind,e.display_title AS name,
        coalesce(s.season_number,above.season_number) AS season,p.episode_number AS episode,
        t.disc_number AS disc,t.track_number AS track,e.year,
        CASE m.match_state WHEN 'ready' THEN 'matched' WHEN 'needs_review' THEN 'review'
             WHEN 'queued' THEN 'searching' WHEN 'pending' THEN 'searching'
             WHEN 'failed' THEN 'failed' ELSE 'none' END AS state,
        EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id) AS edited,
        e.kind<>'track'
          AND NOT EXISTS (SELECT FROM entities_details d WHERE d.entity_id=e.id
              AND d.key=CASE e.kind WHEN 'artist' THEN 'artwork_portrait'
                  WHEN 'episode' THEN 'artwork_still' WHEN 'album' THEN 'artwork_cover'
                  WHEN 'book' THEN 'artwork_cover' ELSE 'artwork_poster' END)
          AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=e.id
              AND o.key IN ('artwork_poster','artwork_still')) AS missing_picture,
        EXISTS (SELECT FROM entities c WHERE c.parent_id=e.id AND c.available) AS has_children
    FROM unnest($1::uuid[]) WITH ORDINALITY w(id,n)
    JOIN entities e ON e.id=w.id
    LEFT JOIN entity_metadata m ON m.entity_id=e.id
    LEFT JOIN tv_seasons s ON s.id=e.id
    LEFT JOIN tv_seasons above ON above.id=e.parent_id AND e.kind='episode'
    LEFT JOIN tv_episodes p ON p.id=e.id
    LEFT JOIN music_tracks t ON t.id=e.id
    ORDER BY w.n";

async fn tree(
    editor: Editor,
    State(pool): State<PgPool>,
    Path(Identity { id: library }): Path<Identity>,
    Query(query): Query<TreeQuery>,
) -> Result<Json<TreePage>> {
    if !editor.0.rights.admin && !editor.0.rights.libraries.contains(&library) {
        return Err(missing());
    }
    let after = cursor(query.after.as_deref())?;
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
        .and_then(|last| serde_json::to_vec(&(last.1, last.2, &last.3, last.0)).ok())
        .map(|bytes| URL_SAFE_NO_PAD.encode(bytes));
    let rows = sqlx::query_as(ROWS)
        .bind(found.iter().map(|row| row.0).collect::<Vec<_>>())
        .fetch_all(&pool)
        .await?;
    Ok(Json(TreePage { rows, next }))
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
    // A parent that is hidden is still named. One that is gone ends the way.
    let path = sqlx::query_as(
        "WITH RECURSIVE up(id,parent_id,depth) AS (
             SELECT id,parent_id,0 FROM entities WHERE id=$1
             UNION ALL
             SELECT e.id,e.parent_id,up.depth+1 FROM up JOIN entities e ON e.id=up.parent_id
             WHERE up.depth<4
         )
         SELECT e.id,e.kind,e.display_title AS name,
             coalesce(s.season_number,above.season_number) AS season,p.episode_number AS episode,
             t.disc_number AS disc,t.track_number AS track
         FROM up JOIN entities e ON e.id=up.id
         LEFT JOIN tv_seasons s ON s.id=e.id
         LEFT JOIN tv_seasons above ON above.id=e.parent_id AND e.kind='episode'
         LEFT JOIN tv_episodes p ON p.id=e.id
         LEFT JOIN music_tracks t ON t.id=e.id
         ORDER BY up.depth DESC",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    let row = sqlx::query_as(ROWS).bind(vec![id]).fetch_one(&pool).await?;
    Ok(Json(ItemPath {
        library_id,
        path,
        row,
    }))
}
