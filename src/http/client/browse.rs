//! Server-owned shelves. Only hydrate the selected IDs and their ancestors.
//! The client can navigate the entire library without downloading the index.
mod dashboard;
mod detail;
mod home;
mod media;
mod saved;
mod search;
use super::*;
use crate::http::bulk;
use sqlx::{Postgres, QueryBuilder, types::Json as SqlJson};
use std::collections::{BTreeMap, HashSet};

const DETAIL_LIMIT: u32 = 200;
/// Rows in a Home or dashboard section page that names no limit.
const SECTION_PAGE: u32 = 24;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/items/{id}/continue",
            put_with(set_continue, |op| {
                protected(op)
                    .id("setContinueVisibility")
                    .tag("Playback")
                    .summary("Hide or restore a saved position on this account’s Continue shelf")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/browse/revision",
            get_with(revision, |op| {
                protected(op)
                    .id("browseRevision")
                    .tag("Library")
                    .summary("Check this account’s visible library revision")
                    .response::<200, Json<Revision>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/watched",
            put_with(watched, |op| {
                protected(op)
                    .id("markWatched")
                    .tag("Library")
                    .summary("Set completion on a video, audiobook or audiobook chapter")
                    .response::<200, Json<progress::WatchedItem>>()
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/items/{id}/watched/undo",
            post_with(bulk::undo_catalog, |op| {
                protected(op)
                    .id("undoWatched")
                    .tag("Library")
                    .summary("Restore watched states that have not changed since the edit")
                    .response::<200, Json<bulk::Restored>>()
            }),
        )
        .api_route(
            "/v1/browse",
            get_with(browse, |op| {
                protected(op)
                    .id("browse")
                    .tag("Library")
                    .summary(
                        "Read the signed-in dashboard, a library page, search results or a title",
                    )
                    .response::<200, Json<BrowseResponse>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/browse/resolve",
            post_with(resolve, |op| {
                protected(op)
                    .id("resolveItems")
                    .tag("Library")
                    .summary(
                        "Hydrate up to 100 granted queue or list items, including their parents",
                    )
                    .response::<200, Json<Page>>()
                    .response::<400, Json<Problem>>()
            }),
        )
}

#[derive(Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
enum View {
    #[default]
    Home,
    Dashboard,
    Library,
    Search,
    Detail,
    Saved,
    Lists,
    Music,
    Shuffle,
    Playlist,
    Person,
    Facets,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Asc,
    Desc,
}

impl Direction {
    fn sql(self) -> &'static str {
        match self {
            Self::Asc => " ASC",
            Self::Desc => " DESC",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(default)]
struct Browse {
    view: View,
    /// movies, tv, series, anime, music, albums, songs, books or audiobooks.
    /// Search also accepts episodes, collections and people. Omit the group for an overview.
    group: Option<String>,
    library_id: Option<Uuid>,
    /// Detail item or optional artist/album for a queue.
    id: Option<Uuid>,
    q: String,
    list: Option<String>,
    person: Option<String>,
    genre: Option<String>,
    year: Option<i32>,
    decade: Option<i32>,
    content_rating: Option<String>,
    collection: Option<String>,
    country: Option<String>,
    studio: Option<String>,
    role: Option<CreditRole>,
    filter: Option<String>,
    field: Option<FacetField>,
    #[serde(rename = "type")]
    row_type: Option<String>,
    sort: Option<String>,
    order: Option<Direction>,
    seed: Option<i64>,
    /// A Home or dashboard section ID: one page of that section from `offset`.
    section: Option<String>,
    limit: Option<u32>,
    offset: u32,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum BrowseResponse {
    Library(Box<Page>),
    Facets(FacetPage),
}

#[derive(Default, Serialize, JsonSchema)]
#[schemars(rename = "BrowsePage")]
struct Page {
    #[serde(skip_serializing_if = "Option::is_none")]
    music: Option<media::Music>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reading: Option<media::ReadingDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved: Option<saved::Saved>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lists: Option<Vec<saved::ListCard>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search: Option<search::Search>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<detail::VideoDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dashboard: Option<dashboard::Dashboard>,
    #[serde(skip_serializing_if = "Option::is_none")]
    home: Option<home::Home>,
    /// A page of a dashboard's Collections section, with their covers in `results`.
    #[serde(skip_serializing_if = "Option::is_none")]
    collections: Option<Vec<dashboard::DashboardCollection>>,
    people: Vec<PersonHit>,
    revision: Option<Revision>,
    /// Display records, including ancestors of the selected items.
    items: Vec<Item>,
    /// Requested audiobook chapters. The parent books are in items.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chapters: Vec<reading::ResolvedChapter>,
    /// Ordered, stable local item IDs. The server decides membership and order.
    shelves: BTreeMap<String, Vec<Uuid>>,
    totals: BTreeMap<String, i64>,
    libraries: Vec<Library>,
    genres: Vec<String>,
    next_offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    letters: Option<Vec<Letter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<LibraryOptions>,
}

#[derive(Deserialize, JsonSchema)]
struct Resolve {
    ids: Vec<Uuid>,
}

async fn resolve(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Resolve>,
) -> Result<Json<Page>, ApiError> {
    if input.ids.len() > 100 {
        return Err(invalid());
    }
    let mut page = Page::default();
    page.shelves.insert("results".into(), input.ids);
    page.hydrate(&pool, session.user, true).await?;
    Ok(Json(page))
}

fn kinds(group: Option<&str>) -> Result<Vec<&'static str>, ApiError> {
    Ok(match group.unwrap_or("all") {
        "movies" => vec!["movie"],
        "tv" => vec!["tv", "anime"],
        "series" => vec!["tv"],
        "anime" => vec!["anime"],
        "music" => vec!["artist"],
        "albums" => vec!["album"],
        "songs" => vec!["track"],
        "books" => vec!["book"],
        "audiobooks" => vec!["audiobook"],
        "all" => vec!["movie", "tv", "anime", "artist", "book"],
        _ => return Err(invalid()),
    })
}

/// A section page's limit and offset, and the rows to read: one past the page tells whether more follow.
fn section_window(f: &Browse) -> (u32, i64, i64) {
    let limit = f.limit.unwrap_or(SECTION_PAGE).clamp(1, 100);
    (limit, i64::from(f.offset), i64::from(limit) + 1)
}

impl Page {
    fn put(&mut self, key: &str, ids: Vec<Uuid>) {
        self.shelves.insert(key.to_string(), ids);
    }

    /// One page of a section in `results`. `ids` may hold a row past the page.
    fn section_page(&mut self, f: &Browse, limit: u32, total: i64, mut ids: Vec<Uuid>) {
        if ids.len() > limit as usize {
            ids.truncate(limit as usize);
            self.next_offset = Some(f.offset + limit);
        }
        self.total = Some(total);
        self.put("results", ids);
    }

    async fn home(&mut self, pool: &PgPool, user: Uuid, libs: &[Uuid]) -> Result<(), ApiError> {
        let totals: Vec<(String, i64)> = sqlx::query_as(
            "SELECT kind,count(*) FROM browse_item WHERE library_id=ANY($1) GROUP BY kind",
        )
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.totals.extend(totals);
        let counts:Vec<(String,i64)>=sqlx::query_as(
          "SELECT 'saved_'||CASE WHEN b.kind='anime' THEN 'tv' ELSE b.kind END,count(*) FROM profile_entry u
           JOIN browse_item b ON b.id=u.item_id WHERE u.account_id=$1 AND u.section='saved' AND b.library_id=ANY($2) GROUP BY 1")
          .bind(user).bind(libs).fetch_all(pool).await?;
        self.totals.extend(counts);
        // Independent limits keep even a library of hundreds of thousands of songs bounded.
        let kinds = &[
            "movie",
            "tv",
            "anime",
            "artist",
            "album",
            "book",
            "audiobook",
        ];
        let newest = home::newest(pool, libs, kinds, 0, 16).await?;
        self.shelves.extend(newest);
        let shows = sqlx::query_scalar(
            "SELECT id FROM browse_item WHERE kind IN ('tv','anime') AND library_id=ANY($1)
        ORDER BY added_at DESC,year DESC NULLS LAST,id LIMIT 16",
        )
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.put("shows", shows);
        let rows:Vec<(String,Vec<Uuid>)>=sqlx::query_as(
            "SELECT l.id::text,ARRAY(SELECT id FROM browse_item b WHERE b.library_id=l.id
             AND b.kind=CASE WHEN l.kind='movies' THEN 'movie' WHEN l.kind='books' THEN 'book' ELSE l.kind END
             ORDER BY b.added_at DESC,b.year DESC NULLS LAST,b.id LIMIT 12)
             FROM library l WHERE l.id=ANY($1) AND kind IN ('movies','tv','anime','books') ORDER BY l.name LIMIT 36")
            .bind(libs).fetch_all(pool).await?;
        self.shelves.extend(rows);
        let (rated, top) = home::top_rated(pool, libs, 0, 16).await?;
        self.totals.insert("top".into(), rated);
        self.put("top", top);
        let continuing =
            progress::continuing(pool, user, libs, &mut self.totals, &home::CONTINUE, 0, 24)
                .await?;
        self.put("continuing", continuing);
        let recent: Vec<Uuid>=sqlx::query_scalar("SELECT b.id FROM media_progress p JOIN browse_item b ON b.id=p.item_id
            WHERE account_id=$1 AND library_id=ANY($2) AND b.kind='track' ORDER BY updated_at DESC LIMIT 24")
            .bind(user).bind(libs).fetch_all(pool).await?;
        let side: Vec<Uuid> = sqlx::query_scalar(
            "SELECT artist FROM (
                SELECT album.parent_id AS artist,r.pos
                FROM unnest($1::uuid[]) WITH ORDINALITY AS r(id,pos)
                JOIN browse_item t ON t.id=r.id
                JOIN browse_item album ON album.id=t.parent_id AND album.library_id=t.library_id
                UNION ALL
                SELECT id,24+pos FROM unnest($2::uuid[]) WITH ORDINALITY AS a(id,pos)
             ) artists WHERE artist IS NOT NULL GROUP BY artist ORDER BY min(pos) LIMIT 16",
        )
        .bind(&recent)
        .bind(&self.shelves["artist"])
        .fetch_all(pool)
        .await?;
        self.put("sidebar_artists", side);
        self.put("listening", recent);
        // Pending files get inspected at playback. For a series return one
        // actual episode, so opening Home never loads the entire episode guide.
        let features = sqlx::query_scalar(
            "SELECT b.id FROM browse_item b WHERE b.library_id=ANY($1)
            AND b.kind IN ('movie','episode') AND EXISTS (
              SELECT FROM media_source s JOIN library_file f ON f.id=s.file_id
              WHERE s.item_id=b.id AND NOT f.retired AND f.missing_since IS NULL
              AND NOT(f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true')
            ORDER BY b.rating DESC NULLS LAST,b.year DESC NULLS LAST,b.id LIMIT 12",
        )
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.put("playable", features);
        // Hydration can return immediately for an empty library or a new account.
        self.put("featured", Vec::new());
        Ok(())
    }

    async fn hydrate(&mut self, pool: &PgPool, user: Uuid, resolve: bool) -> Result<(), ApiError> {
        let ids: Vec<_> = self
            .shelves
            .values()
            .flatten()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let mut expanded:Vec<Uuid>=sqlx::query_scalar(
            "SELECT DISTINCT k FROM browse_item x JOIN library_access g ON g.library_id=x.library_id AND g.account_id=$1
            LEFT JOIN browse_item p ON p.id=x.parent_id AND p.library_id=x.library_id
            CROSS JOIN LATERAL unnest(ARRAY[x.id,x.parent_id,p.parent_id]) k
            WHERE x.id=ANY($2) AND k IS NOT NULL")
            .bind(user).bind(&ids).fetch_all(pool).await?;
        let mut selection = reading::Selection::default();
        if resolve {
            let known: HashSet<_> = expanded.iter().copied().collect();
            let missing: HashSet<_> = ids.into_iter().filter(|id| !known.contains(id)).collect();
            if !missing.is_empty() {
                let mut conn = pool.acquire().await?;
                selection.parents =
                    reading::resolve_chapters(&mut conn, user, missing, false).await?;
                expanded.extend(selection.parents.values().copied());
            }
        }
        let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
            .bind(user)
            .bind(expanded)
            .fetch_all(pool)
            .await?;
        display::decorate_selection(pool, user, &mut items, true, &mut selection).await?;
        self.chapters = selection.records;
        // Preserve the server's sibling order when clients group these rows
        // into seasons, discographies and track lists. Shelf order is separate.
        items.sort_by(|a, b| {
            use std::cmp::Reverse;
            let release = |i: &Item| Reverse((i.kind == "album").then_some(i.year));
            let number = |n: Option<i32>| n.unwrap_or(i32::MAX);
            release(a)
                .cmp(&release(b))
                .then_with(|| a.parent_id.cmp(&b.parent_id))
                .then_with(|| number(a.disc).cmp(&number(b.disc)))
                .then_with(|| number(a.number).cmp(&number(b.number)))
                .then_with(|| a.title.cmp(&b.title))
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(children) = self.shelves.get("children") {
            let rank: std::collections::HashMap<_, _> = children
                .iter()
                .enumerate()
                .map(|(i, id)| (*id, i))
                .collect();
            items.sort_by_key(|row| rank.get(&row.id).copied().unwrap_or(usize::MAX));
        }
        let visible: HashSet<_> = items
            .iter()
            .map(|i| i.id)
            .chain(self.chapters.iter().map(reading::ResolvedChapter::id))
            .collect();
        for row in self.shelves.values_mut() {
            row.retain(|id| visible.contains(id));
        }
        if self.shelves.contains_key("playable") {
            let records: std::collections::HashMap<_, _> =
                items.iter().map(|r| (r.id, r)).collect();
            let mut selected = Vec::new();
            for id in self.shelves["continuing"]
                .iter()
                .chain(&self.shelves["playable"])
            {
                let Some(item) = records.get(id).filter(|r| r.playable == Some(true)) else {
                    continue;
                };
                let root = if item.kind == "episode" {
                    item.parent_id
                        .and_then(|season| records.get(&season)?.parent_id)
                } else {
                    Some(item.id)
                };
                if let Some(key) = root
                    && records
                        .get(&key)
                        .is_some_and(|r| r.display.backdrop.is_some())
                    && !selected.contains(&key)
                {
                    selected.push(key);
                }
                if selected.len() == 5 {
                    break;
                }
            }
            self.put("featured", selected);
        }
        self.items = items;
        Ok(())
    }

    async fn detail(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<Value, ApiError> {
        let id = f.id.ok_or_else(invalid)?;
        let kind: String =
            sqlx::query_scalar("SELECT kind FROM browse_item WHERE id=$1 AND library_id=ANY($2)")
                .bind(id)
                .bind(libs)
                .fetch_one(pool)
                .await?;
        self.put("detail", vec![id]);
        if matches!(kind.as_str(), "book" | "audiobook") {
            self.reading_shelf(pool, libs, f, id, &kind).await?;
        }
        let mut links = crate::metadata::display_links(pool, id).await?;
        let related = resolve_related(pool, libs, &mut links).await?;
        self.put("related", related);
        self.video_sections(pool, libs, f, &kind, &links).await?;
        if !matches!(
            kind.as_str(),
            "artist" | "album" | "tv" | "anime" | "season" | "episode"
        ) {
            return Ok(links);
        }
        let parent = if kind == "episode" {
            sqlx::query_scalar::<_, Uuid>("SELECT parent_id FROM browse_item WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?
        } else {
            id
        };
        let limit = if kind == "artist" { 100 } else { DETAIL_LIMIT };
        let mut children: Vec<Uuid> = sqlx::query_scalar(
            "SELECT b.id FROM browse_item b JOIN media_item i ON i.id=b.id
             WHERE b.parent_id=$1 AND b.library_id=ANY($2)
             ORDER BY CASE WHEN b.kind='album' THEN b.year END DESC NULLS LAST,i.disc,i.number,b.title,b.id
             LIMIT $3 OFFSET $4",
        )
        .bind(parent).bind(libs).bind(i64::from(limit + 1)).bind(i64::from(f.offset))
        .fetch_all(pool).await?;
        if children.len() > limit as usize {
            children.pop();
            self.next_offset = Some(f.offset + limit);
        }
        if !children.is_empty() && matches!(kind.as_str(), "tv" | "anime" | "artist") {
            // Inline a single season only when it fits. Larger seasons have
            // their own paged view and need just one preview here.
            let single = kind != "artist" && children.len() == 1 && f.offset == 0;
            let mut first: Vec<Uuid> = sqlx::query_scalar(
                "SELECT c.id FROM unnest($1::uuid[]) WITH ORDINALITY AS r(root,rank)
                 CROSS JOIN LATERAL (
                     SELECT b.id,i.disc,i.number,b.title FROM browse_item b JOIN media_item i ON i.id=b.id
                     WHERE b.parent_id=root AND b.library_id=ANY($2)
                     ORDER BY i.disc,i.number,b.title,b.id LIMIT $3
                 ) c ORDER BY r.rank,c.disc,c.number,c.title,c.id",
            )
            .bind(&children).bind(libs).bind(if single { i64::from(DETAIL_LIMIT + 1) } else { 1 })
            .fetch_all(pool).await?;
            if single && first.len() > DETAIL_LIMIT as usize {
                first.truncate(1);
            }
            self.put("previews", first);
        }
        self.put("children", children);
        Ok(links)
    }
}

/// Only the song views that issue a next offset can become queue cursors.
/// Do not persist a general browse request, a library grant, or resolved IDs.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct SongPage {
    view: String,
    group: String,
    library_id: Option<Uuid>,
    id: Option<Uuid>,
    list: Option<String>,
    sort: Option<String>,
    order: Option<String>,
    limit: u32,
    offset: u32,
}

impl SongPage {
    pub(in crate::http) fn bounded(&self, remaining: u32) -> Self {
        Self { limit: self.limit.min(remaining), ..self.clone() }
    }

    pub(in crate::http) fn valid(&self) -> bool {
        self.group == "songs" && (1..=100).contains(&self.limit) && (1..=10_000_000).contains(&self.offset)
            && self.sort.as_ref().is_none_or(|s| s.len() <= 40 && s != "shuffle")
            && self.order.as_deref().is_none_or(|s| matches!(s, "asc" | "desc"))
            && match self.view.as_str() {
                "playlist" => self.list.as_ref().is_some_and(|s| !s.is_empty() && s.len() <= 160) && self.id.is_none(),
                "library" => self.list.is_none(),
                _ => false,
            }
    }
}

pub(in crate::http) async fn queue_page(
    pool: &PgPool, user: Uuid, cursor: &SongPage,
) -> Result<(Vec<Uuid>, Option<SongPage>), ApiError> {
    if !cursor.valid() { return Err(invalid()); }
    let input: Browse = serde_json::from_value(serde_json::to_value(cursor).map_err(ApiError::unavailable)?)
        .map_err(|_| invalid())?;
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN library l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.kind='music' AND ($2::uuid IS NULL OR g.library_id=$2)",
    ).bind(user).bind(cursor.library_id).fetch_all(pool).await?;
    if libraries.is_empty() { return Err(hidden()); }
    if let Some(id) = cursor.id {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM media_item WHERE id=$1 AND available
            AND kind IN ('artist','album') AND library_id=ANY($2)")
            .bind(id).bind(&libraries).fetch_one(pool).await?;
    }
    let mut page = Page::default();
    match input.view {
        View::Library => page.library_page(pool, user, &libraries, &input).await?,
        View::Playlist => page.queue_results(pool, user, &libraries, &input).await?,
        _ => return Err(invalid()),
    }
    let next = page.next_offset.filter(|&n| n > cursor.offset && n <= 10_000_000)
        .map(|offset| SongPage { offset, ..cursor.clone() });
    Ok((page.shelves.remove("results").unwrap_or_default(), next))
}

async fn browse(
    session: Session,
    State(pool): State<PgPool>,
    Query(f): Query<Browse>,
) -> Result<Json<BrowseResponse>, ApiError> {
    if f.q.len() > 256 || f.offset > 10_000_000 || f.genre.as_ref().is_some_and(|v| v.len() > 256) {
        return Err(invalid());
    }
    let user = session.user;
    let mut page = Page::default();
    let allowed: Vec<Uuid> = if matches!(f.view, View::Dashboard) {
        page.revision = Some(fingerprint(&pool, user).await?);
        page.libraries = dashboard::libraries(&pool, user, &f).await?;
        page.libraries.iter().map(|l| l.id).collect()
    } else if matches!(f.view, View::Home) {
        page.revision = Some(fingerprint(&pool, user).await?);
        page.libraries = libraries(session, State(pool.clone())).await?.0;
        page.libraries.iter().map(|l| l.id).collect()
    } else {
        sqlx::query_scalar("SELECT library_id FROM library_access WHERE account_id=$1")
            .bind(user)
            .fetch_all(&pool)
            .await?
    };
    let libs = if let Some(id) = f.library_id {
        if !allowed.contains(&id) {
            return Err(hidden());
        }
        vec![id]
    } else {
        allowed
    };
    let mut links = None;
    match f.view {
        View::Facets => {
            return Ok(Json(BrowseResponse::Facets(
                facet_page(&pool, &libs, &f).await?,
            )));
        }
        View::Home if f.section.is_some() => page.home_section(&pool, user, &libs, &f).await?,
        View::Home => page.home(&pool, user, &libs).await?,
        View::Dashboard if f.section.is_some() => {
            page.dashboard_section(&pool, user, &libs, &f).await?
        }
        View::Dashboard => page.dashboard(&pool, user, &libs, &f).await?,
        View::Shuffle if f.filter.as_deref() == Some("unwatched") => page.put(
            "results",
            dashboard::roulette(&pool, user, &libs, &f).await?,
        ),
        View::Detail => links = Some(page.detail(&pool, &libs, &f).await?),
        View::Person => page.person(&pool, &libs, &f).await?,
        View::Search => page.search(&pool, &libs, &f).await?,
        View::Lists => page.list_cards(&pool, user, &libs, &f).await?,
        View::Music => page.music(&pool, user, &libs, &f).await?,
        View::Library | View::Saved => page.library_page(&pool, user, &libs, &f).await?,
        View::Shuffle | View::Playlist => page.queue_results(&pool, user, &libs, &f).await?,
    }
    page.hydrate(&pool, user, false).await?;
    if matches!(f.view, View::Dashboard) {
        page.finish_dashboard();
    } else if matches!(f.view, View::Home) && f.section.is_none() {
        page.home = Some(page.home_layout(&pool, user).await?);
    }
    if f.section.is_some() {
        page.libraries.clear();
    }
    if let Some(links) = links {
        let row = page
            .items
            .iter_mut()
            .find(|row| Some(row.id) == f.id)
            .ok_or_else(hidden)?;
        super::video_neighbors(&pool, user, row).await?;
        if let Value::Object(details) = links
            && let Some(fields) = row.display.details.as_object_mut()
        {
            fields.extend(details);
        }
        if let Some(reading) = &mut page.reading {
            reading.actions(row);
        }
        page.finish_detail(f.library_id)?;
    }
    // Even a one-album mix stays in track mode. Only a request for the
    // specific album carries album semantics, including subsequent pages.
    if let Some(id) = f.id
        && (matches!(f.view, View::Detail)
            || (matches!(f.view, View::Library) && f.sort.as_deref() == Some("sequence")))
    {
        for item in &mut page.items {
            item.album_playback = item.kind == "track" && item.parent_id == Some(id);
        }
    }
    if let Some(person) = f.person.as_ref().filter(|_| matches!(f.view, View::Person)) {
        let ids: Vec<_> = page.items.iter().map(|i| i.id).collect();
        let roles: Vec<(Uuid, String, Value)> = sqlx::query_as(
            "SELECT item_id,department,jsonb_agg(credit ORDER BY name) FROM visible_credit
            WHERE item_id=ANY($1) AND person=$2 GROUP BY item_id,department",
        )
        .bind(ids)
        .bind(person)
        .fetch_all(&pool)
        .await?;
        for (key, section, entries) in roles {
            if let Some(item) = page.items.iter_mut().find(|i| i.id == key) {
                item.display.details[&section] = entries;
            }
        }
        page.items.sort_by_key(|i| std::cmp::Reverse(i.year));
    }
    if f.library_id.is_some() || matches!(f.view, View::Lists | View::Saved | View::Search | View::Music)
        || page.reading.is_some()
    {
        let still_allowed: bool = sqlx::query_scalar(
            "SELECT count(*)=cardinality($2::uuid[]) FROM library_access
             WHERE account_id=$1 AND library_id=ANY($2)",
        )
        .bind(user).bind(&libs).fetch_one(&pool).await?;
        if !still_allowed {
            return Err(hidden());
        }
    }
    Ok(Json(BrowseResponse::Library(Box::new(page))))
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum CreditRole {
    Director,
    Actor,
    Writer,
    Producer,
}

impl CreditRole {
    fn id(self) -> &'static str {
        match self {
            Self::Director => "director",
            Self::Actor => "actor",
            Self::Writer => "writer",
            Self::Producer => "producer",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum FacetField {
    Genre,
    Year,
    Decade,
    ContentRating,
    Collection,
    Director,
    Actor,
    Writer,
    Producer,
    Country,
    Studio,
}

const CREDIT_MATCH: &str = "c.entity_id=b.credit_entity AND c.language=b.credit_language";
const CREDIT_ROLE: &str = "browse_role(c.department,c.credit)";
const FIELD_AVAILABILITY: &[(&str, &str)] = &[
    ("genre", "cardinality(b.genres)>0"),
    ("year", "b.year IS NOT NULL"),
    ("decade", "b.year IS NOT NULL"),
    ("content_rating", "b.content_rating IS NOT NULL"),
    (
        "collection",
        "b.collection_id IS NOT NULL AND b.collection_name IS NOT NULL",
    ),
    ("country", "cardinality(b.countries)>0"),
    ("studio", "cardinality(b.studios)>0"),
];
const CREDIT_ROLES: &[CreditRole] = &[
    CreditRole::Director,
    CreditRole::Actor,
    CreditRole::Writer,
    CreditRole::Producer,
];

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct FacetValue {
    id: String,
    label: String,
    count: i64,
}

#[derive(Serialize, JsonSchema)]
struct FacetPage {
    values: Vec<FacetValue>,
    next_offset: Option<u32>,
}

fn scope(sql: &mut QueryBuilder<Postgres>, libs: &[Uuid], kinds: &[&str]) {
    // Equality on both leading keys lets a single-library page read in index order.
    sql.push(" WHERE b.library_id=");
    if let [library] = libs {
        sql.push_bind(*library);
    } else {
        sql.push("ANY(").push_bind(libs).push(")");
    }
    sql.push(" AND b.kind=");
    if let [kind] = kinds {
        sql.push_bind(*kind);
    } else {
        sql.push("ANY(").push_bind(kinds).push(")");
    }
}

async fn facet_page(pool: &PgPool, libs: &[Uuid], f: &Browse) -> Result<FacetPage, ApiError> {
    let field = f.field.ok_or_else(invalid)?;
    let kinds = kinds(f.group.as_deref())?;
    let limit = f.limit.unwrap_or(60).clamp(1, 100);
    let (id, label, join, role) = match field {
        FacetField::Genre => (
            "v.value",
            "v.value",
            " CROSS JOIN LATERAL unnest(b.genres) v(value)",
            None,
        ),
        FacetField::Year => ("b.year::text", "b.year::text", "", None),
        FacetField::Decade => (
            "(b.year/10*10)::text",
            "(b.year/10*10)::text||'s'",
            "",
            None,
        ),
        FacetField::ContentRating => ("b.content_rating", "b.content_rating", "", None),
        FacetField::Collection => ("b.collection_id", "b.collection_name", "", None),
        FacetField::Country => (
            "v.value",
            "v.value",
            " CROSS JOIN LATERAL unnest(b.countries) v(value)",
            None,
        ),
        FacetField::Studio => (
            "v.value",
            "v.value",
            " CROSS JOIN LATERAL unnest(b.studios) v(value)",
            None,
        ),
        person => {
            let role = match person {
                FacetField::Director => CreditRole::Director,
                FacetField::Actor => CreditRole::Actor,
                FacetField::Writer => CreditRole::Writer,
                FacetField::Producer => CreditRole::Producer,
                _ => unreachable!(),
            };
            (
                "c.person",
                "c.name",
                " JOIN browse_credit c ON ",
                Some(role),
            )
        }
    };
    let mut sql = QueryBuilder::new("SELECT id,label,count FROM (SELECT ");
    sql.push(id)
        .push(" AS id,min(")
        .push(label)
        .push(") AS label,");
    if role.is_some() {
        sql.push("count(DISTINCT b.id)");
    } else {
        sql.push("count(*)");
    }
    sql.push(" AS count FROM browse_item b").push(join);
    if role.is_some() {
        sql.push(CREDIT_MATCH);
    }
    scope(&mut sql, libs, &kinds);
    sql.push(" AND ")
        .push(id)
        .push(" IS NOT NULL AND ")
        .push(label)
        .push(" IS NOT NULL");
    if let Some(role) = role {
        sql.push(" AND ")
            .push(CREDIT_ROLE)
            .push("=")
            .push_bind(role.id());
    }
    sql.push(" GROUP BY 1) facet_counts");
    if !f.q.trim().is_empty() {
        sql.push(" WHERE strpos(browse_fold(label),browse_fold(")
            .push_bind(&f.q)
            .push("))>0");
    }
    sql.push(" ORDER BY ");
    if matches!(field, FacetField::Year | FacetField::Decade) {
        sql.push("id::int DESC,");
    } else if role.is_some() {
        sql.push("count DESC,");
    }
    sql.push("browse_fold(label) COLLATE \"C\",label,id LIMIT ")
        .push_bind(i64::from(limit + 1))
        .push(" OFFSET ")
        .push_bind(i64::from(f.offset));
    let mut values: Vec<FacetValue> = sql.build_query_as().fetch_all(pool).await?;
    let next_offset = (values.len() > limit as usize).then_some(f.offset + limit);
    values.truncate(limit as usize);
    Ok(FacetPage {
        values,
        next_offset,
    })
}

const UNWATCHED: &str =
    "h.state IS NULL AND b.kind IN ('movie','tv','anime','episode','book','audiobook','track')";
const QUICK_FILTERS: &[(&str, &str)] = &[
    ("unwatched", UNWATCHED),
    ("in_progress", "h.state='in_progress'"),
    ("watched", "h.state='watched'"),
    ("uhd", "b.uhd"),
    ("hdr", "b.hdr"),
    ("dolby_vision", "b.dolby_vision"),
    ("hdr10_plus", "b.hdr10_plus"),
    ("atmos", "b.atmos"),
    ("unmatched", "b.unmatched"),
    ("duplicates", "b.duplicates"),
];
const SORT_FIELDS: &[(&str, &str)] = &[
    ("title", "b.sort_title"),
    ("year", "b.year"),
    ("release", "b.release_date"),
    ("rating", "b.rating"),
    ("critic_rating", "b.critic_rating"),
    ("audience_rating", "b.audience_rating"),
    ("content_rating", "b.content_rating"),
    ("duration", "coalesce(b.duration_ms,b.runtime_ms)"),
    ("progress", "h.progress"),
    ("added", "b.added_at"),
    ("viewed", "h.viewed"),
    ("resolution", "b.resolution"),
    ("bitrate", "b.bitrate"),
];

#[derive(Deserialize, Serialize, JsonSchema)]
struct Letter {
    letter: String,
    offset: i64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct FilterCount {
    id: String,
    count: i64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct LibraryType {
    id: String,
    label: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct LibraryOptions {
    filters: Vec<FilterCount>,
    fields: Vec<String>,
    sorts: Vec<String>,
    types: Vec<LibraryType>,
}

#[derive(sqlx::FromRow)]
struct LibraryAvailability {
    kinds: Vec<String>,
    counts: Vec<i64>,
    fields: Vec<String>,
    sorts: Vec<String>,
    genres: Vec<String>,
}

fn start_history(sql: &mut QueryBuilder<Postgres>, user: Uuid, libs: &[Uuid], kinds: &[&str]) {
    let series = kinds.iter().any(|k| matches!(*k, "tv" | "anime"));
    sql.push("WITH viewer AS (SELECT ").push_bind(user).push("::uuid account_id),
        activity AS (SELECT p.item_id, b.parent_id,b.kind,b.library_id,
        CASE WHEN p.finished THEN 'watched' ELSE 'in_progress' END state,
        CASE WHEN p.finished THEN 1.0
        WHEN b.kind IN ('book','audiobook') AND p.reading_state ? 'fraction'
            THEN (p.reading_state->>'fraction')::double precision
        WHEN p.unit='ms' THEN
            CASE WHEN coalesce(b.duration_ms,b.runtime_ms)>0
                 THEN least(1.0,p.position::double precision/coalesce(b.duration_ms,b.runtime_ms)) END
        END progress, p.updated_at viewed
        FROM media_progress p JOIN browse_item b ON b.id=p.item_id CROSS JOIN viewer v WHERE p.account_id=v.account_id
        AND (p.finished OR p.position>0 OR p.reading_state->'active'='true'::jsonb) AND b.library_id=ANY(")
        .push_bind(libs).push(")), ");
    if series {
        sql.push(
            "roots AS (
            SELECT DISTINCT r.id,r.library_id,r.kind FROM activity a
            JOIN browse_item s ON s.id=a.parent_id AND s.library_id=a.library_id AND s.kind='season'
            JOIN browse_item r ON r.id=s.parent_id AND r.library_id=a.library_id
            WHERE a.kind='episode'), ",
        )
        .push(progress::EPISODES)
        .push(", ");
    }
    sql.push("history AS (SELECT item_id,state,progress,viewed FROM activity");
    if series {
        sql.push(
            " UNION ALL SELECT root,CASE WHEN watched=total THEN 'watched' ELSE 'in_progress' END,
            fraction,viewed FROM episode_summary WHERE viewed IS NOT NULL",
        );
    }
    sql.push(") ");
}

fn row_type(id: &str) -> Option<(&'static [&'static str], &'static str)> {
    Some(match id {
        "movies" => (&["movie"], "Movies"),
        "shows" => (&["tv", "anime"], "Shows"),
        "artists" => (&["artist"], "Artists"),
        "albums" => (&["album"], "Albums"),
        "songs" => (&["track"], "Songs"),
        "books" => (&["book"], "Books"),
        "audiobooks" => (&["audiobook"], "Audiobooks"),
        _ => return None,
    })
}

async fn library_options(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    kinds: &[&str],
) -> Result<(LibraryOptions, Vec<String>), ApiError> {
    let mut sql = QueryBuilder::new("");
    start_history(&mut sql, user, libs, kinds);
    sql.push(", stats AS (SELECT array_agg(DISTINCT b.kind) kinds,");
    for (id, condition) in QUICK_FILTERS {
        sql.push("count(*) FILTER (WHERE ")
            .push(*condition)
            .push(") AS ")
            .push(*id)
            .push(",");
    }
    for (id, condition) in FIELD_AVAILABILITY {
        sql.push("bool_or(")
            .push(*condition)
            .push(") AS has_")
            .push(*id)
            .push(",");
    }
    for (id, expression) in SORT_FIELDS {
        sql.push("bool_or(")
            .push(*expression)
            .push(" IS NOT NULL) AS sort_")
            .push(*id)
            .push(",");
    }
    sql.push("count(*) AS total FROM browse_item b LEFT JOIN history h ON h.item_id=b.id");
    scope(&mut sql, libs, kinds);
    sql.push("), credited AS (SELECT DISTINCT ")
        .push(CREDIT_ROLE)
        .push(" AS role FROM browse_item b JOIN browse_credit c ON ")
        .push(CREDIT_MATCH);
    scope(&mut sql, libs, kinds);
    sql.push(" AND b.credit_entity IS NOT NULL)");
    sql.push(" SELECT coalesce(kinds,'{}') kinds, ARRAY[");
    {
        let mut counts = sql.separated(",");
        for (id, _) in QUICK_FILTERS {
            counts.push(*id);
        }
    }
    sql.push("] counts, array_remove(ARRAY[");
    {
        let mut fields = sql.separated(",");
        for (id, _) in FIELD_AVAILABILITY {
            fields
                .push("CASE WHEN has_")
                .push_unseparated(*id)
                .push_unseparated(" THEN ")
                .push_bind_unseparated(*id)
                .push_unseparated(" END");
        }
        for role in CREDIT_ROLES {
            fields
                .push("CASE WHEN ")
                .push_bind_unseparated(role.id())
                .push_unseparated(" IN (SELECT role FROM credited) THEN ")
                .push_bind_unseparated(role.id())
                .push_unseparated(" END");
        }
    }
    sql.push("],NULL) fields, array_remove(ARRAY[");
    {
        let mut sorts = sql.separated(",");
        for (id, _) in SORT_FIELDS {
            sorts
                .push("CASE WHEN sort_")
                .push_unseparated(*id)
                .push_unseparated(" THEN ")
                .push_bind_unseparated(*id)
                .push_unseparated(" END");
        }
        sorts.push("CASE WHEN total>0 THEN 'random' END");
    }
    sql.push("],NULL) sorts, ARRAY(SELECT DISTINCT unnest(b.genres) g FROM browse_item b");
    scope(&mut sql, libs, kinds);
    sql.push(
        " AND stats.has_genre AND cardinality(b.genres)>0 ORDER BY g LIMIT 100) genres FROM stats",
    );
    let LibraryAvailability {
        kinds: present,
        counts,
        fields,
        mut sorts,
        genres,
    } = sql.build_query_as().fetch_one(pool).await?;
    if present
        .iter()
        .any(|k| matches!(k.as_str(), "track" | "artist" | "album"))
    {
        sorts.push("plays".into());
    }
    let filters = QUICK_FILTERS
        .iter()
        .zip(counts)
        .filter(|(_, count)| *count > 0)
        .map(|((id, _), count)| FilterCount {
            id: (*id).into(),
            count,
        })
        .collect();
    let types = [
        "movies",
        "shows",
        "artists",
        "albums",
        "songs",
        "books",
        "audiobooks",
    ]
    .into_iter()
    .filter_map(|id| {
        let (kinds, label) = row_type(id)?;
        (!present.is_empty() && present.iter().all(|kind| kinds.contains(&kind.as_str()))).then(
            || LibraryType {
                id: id.into(),
                label: label.into(),
            },
        )
    })
    .collect();
    Ok((
        LibraryOptions {
            filters,
            fields,
            sorts,
            types,
        },
        genres,
    ))
}

fn library_filters(
    sql: &mut QueryBuilder<Postgres>,
    f: &Browse,
    quick: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(condition) = quick {
        sql.push(" AND (").push(condition).push(")");
    }
    for (column, value) in [("b.year", f.year), ("b.year/10*10", f.decade)] {
        if let Some(value) = value {
            sql.push(" AND ").push(column).push("=").push_bind(value);
        }
    }
    for (column, value) in [
        ("b.content_rating", f.content_rating.as_deref()),
        ("b.collection_id", f.collection.as_deref()),
    ] {
        if let Some(value) = value {
            if value.is_empty() || value.len() > 256 {
                return Err(invalid());
            }
            sql.push(" AND ").push(column).push("=").push_bind(value);
        }
    }
    for (column, value) in [
        ("b.genres", f.genre.as_deref()),
        ("b.countries", f.country.as_deref()),
        ("b.studios", f.studio.as_deref()),
    ] {
        if let Some(value) = value {
            if value.is_empty() || value.len() > 256 {
                return Err(invalid());
            }
            sql.push(" AND cardinality(")
                .push(column)
                .push(")>0 AND ")
                .push(column)
                .push(" @> ARRAY[")
                .push_bind(value)
                .push("]");
        }
    }
    match (f.person.as_deref(), f.role) {
        (Some(person), Some(role)) if !person.is_empty() && person.len() <= 256 => {
            sql.push(" AND EXISTS (SELECT FROM browse_credit c WHERE ")
                .push(CREDIT_MATCH)
                .push(" AND c.person=")
                .push_bind(person)
                .push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id())
                .push(")");
        }
        (None, None) => {}
        _ => return Err(invalid()),
    }
    if let Some(id) = f.id {
        sql.push(" AND (b.parent_id=")
            .push_bind(id)
            .push(" OR b.parent_id IN (SELECT id FROM browse_item WHERE parent_id=")
            .push_bind(id)
            .push(" AND library_id=b.library_id))");
    }
    Ok(())
}

type LibraryRows = (Vec<Uuid>, Option<i64>, Option<SqlJson<Vec<Letter>>>, Option<SqlJson<Vec<saved::GroupCount>>>);

impl Page {
    async fn library_page(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let saved = matches!(f.view, View::Saved);
        let mut group = kinds(f.group.as_deref())?;
        if saved && f.group.as_deref().unwrap_or("all") == "all" {
            group.push("audiobook");
        }
        let named = if saved {
            saved::named_list(pool, user, f).await?
        } else {
            None
        };
        let mut selected = group.clone();
        let mut visible = saved::ROOTS.to_vec();
        if let Some(id) = &f.row_type {
            let (kinds, _) = row_type(id).ok_or_else(invalid)?;
            selected.retain(|kind| kinds.contains(kind));
            visible.retain(|kind| kinds.contains(kind));
        }
        let sort = f
            .sort
            .as_deref()
            .unwrap_or(if matches!(f.view, View::Library) {
                "title"
            } else {
                "newest"
            });
        let order = f.order.unwrap_or(match sort {
            "title" | "content_rating" | "oldest" | "manual" => Direction::Asc,
            _ => Direction::Desc,
        });
        let sort_key = match sort {
            "manual" if named.is_some() => "member.position",
            "newest" | "oldest" => "b.year",
            "sequence" => "album.year",
            "random" => "hashtextextended(b.id::text,",
            "plays" => "coalesce(listens.plays,0)",
            _ => SORT_FIELDS
                .iter()
                .find(|(id, _)| *id == sort)
                .map(|(_, key)| *key)
                .ok_or_else(invalid)?,
        };
        let quick = f
            .filter
            .as_deref()
            .filter(|id| *id != "all")
            .map(|id| {
                QUICK_FILTERS
                    .iter()
                    .find(|(name, _)| *name == id)
                    .map(|(_, condition)| *condition)
                    .ok_or_else(invalid)
            })
            .transpose()?;
        let words = search_words(pool, &f.q).await?.1;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        let first = f.offset == 0;
        let letters = first && sort == "title";
        let history = sort_key.starts_with("h.")
            || quick.is_some_and(|condition| condition.starts_with("h."));
        let sequence = sort == "sequence";

        let mut sql = QueryBuilder::new("");
        let roots = if saved { &visible } else { &selected };
        if history {
            start_history(&mut sql, user, libs, roots);
            sql.push(", ");
        } else if sort == "plays" {
            sql.push("WITH viewer AS (SELECT ")
                .push_bind(user)
                .push("::uuid AS account_id), ");
        } else {
            sql.push("WITH ");
        }
        if sort == "plays" {
            sql.push("listens AS (")
                .push(include_str!("music_counts.sql"))
                .push("), ");
        }
        if saved {
            saved::members(&mut sql, user, named.as_ref());
        }
        sql.push(if saved { "visible AS (" } else { "matches AS NOT MATERIALIZED (" })
            .push("SELECT b.id,b.kind,")
            .push(sort_key);
        if sort == "random" {
            sql.push_bind(f.seed.unwrap_or_default()).push(")");
        }
        sql.push(" AS sort_key");
        if saved && first {
            sql.push(",b.year IS NOT NULL AS has_year,b.rating IS NOT NULL AS has_rating");
        }
        if sequence {
            sql.push(",b.parent_id,i.disc,i.number");
        }
        sql.push(" FROM browse_item b");
        if saved {
            sql.push(" JOIN members member ON member.id=b.id");
        }
        if sort == "plays" {
            sql.push(" LEFT JOIN listens ON listens.id=b.id");
        }
        if history {
            sql.push(" LEFT JOIN history h ON h.item_id=b.id");
        }
        if sequence {
            sql.push(" JOIN media_item i ON i.id=b.id
                LEFT JOIN browse_item album ON album.id=b.parent_id AND album.library_id=b.library_id");
        }
        scope(&mut sql, libs, roots);
        library_filters(&mut sql, f, quick)?;
        if !words.is_empty() {
            sql.push(" AND b.terms LIKE ")
                .push_bind(&words[0])
                .push(" AND b.terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        if sequence {
            sql.push(" AND (b.kind<>'track' OR EXISTS(SELECT FROM media_source ss JOIN library_file ff ON ss.file_id=ff.id
                WHERE ss.item_id=b.id AND ff.missing_since IS NULL AND NOT ff.retired AND NOT (ff.probe ? 'error')
                    AND ff.probe->>'encrypted' IS DISTINCT FROM 'true'))");
        }
        sql.push(")");
        if saved {
            sql.push(", matches AS (SELECT * FROM visible WHERE kind=ANY(")
                .push_bind(&selected).push("))");
        }
        if letters {
            // One row per letter gives the total and offsets without ranking
            // or materializing each match.
            sql.push(", initials AS (
                SELECT CASE WHEN left(sort_key,1)=' ' THEN '#' ELSE upper(left(sort_key COLLATE \"default\",1)) END letter,
                    count(*) n, ")
                .push(if matches!(order, Direction::Asc) { "min" } else { "max" })
                .push("(sort_key) first_key FROM matches GROUP BY 1),
                offsets AS (SELECT letter,n,first_key,
                    (sum(n) OVER (ORDER BY first_key").push(order.sql()).push(")-n)::bigint AS row_offset FROM initials)");
        }
        sql.push(" SELECT ARRAY(SELECT id FROM matches ORDER BY sort_key")
            .push(order.sql());
        if !matches!(sort, "title" | "added" | "random") {
            sql.push(" NULLS LAST");
        }
        sql.push(",");
        if sequence {
            sql.push("parent_id,disc,number,");
        }
        sql.push("id")
            .push(order.sql())
            .push(" LIMIT ")
            .push_bind(i64::from(limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(f.offset))
            .push("),");
        if letters {
            sql.push(
                "coalesce((SELECT sum(n)::bigint FROM offsets),0),
                coalesce((SELECT jsonb_agg(jsonb_build_object('letter',letter,'offset',row_offset)
                    ORDER BY first_key",
            )
            .push(order.sql())
            .push(") FROM offsets),'[]'::jsonb)");
        } else if first {
            sql.push("(SELECT count(*) FROM matches),NULL::jsonb");
        } else {
            sql.push("NULL::bigint,NULL::jsonb");
        }
        if saved && first {
            sql.push(", (SELECT coalesce(jsonb_agg(g),'[]'::jsonb) FROM (
                SELECT coalesce(kind,'all') AS kind,count(*) AS total,
                       bool_or(has_year) AS has_year,bool_or(has_rating) AS has_rating,
                       (array_agg(id ORDER BY sort_key")
                .push(order.sql()).push(" NULLS LAST,id").push(order.sql())
                .push("))[1] AS cover FROM visible GROUP BY GROUPING SETS ((kind),()) HAVING count(*)>0) g)");
        } else {
            sql.push(", NULL::jsonb");
        }
        let (mut ids, total, letters, counts): LibraryRows = sql.build_query_as().fetch_one(pool).await?;
        self.next_offset = (ids.len() > limit as usize).then_some(f.offset + limit);
        ids.truncate(limit as usize);
        self.put("results", ids);
        self.total = total;
        self.letters = letters.map(|SqlJson(letters)| letters);
        if let Some(SqlJson(counts)) = counts {
            self.saved = Some(saved::layout(self, f, named, counts, sort, libs.is_empty()));
        }
        if first {
            let (options, genres) = library_options(pool, user, libs, &group).await?;
            self.options = Some(options);
            self.genres = genres;
        }
        Ok(())
    }
}

// Search and shuffle accept the same optional genre and artist or album scope.
fn restrict(sql: &mut QueryBuilder<Postgres>, request: &Browse) {
    if let Some(genre) = &request.genre {
        sql.push(" AND ").push_bind(genre).push("=ANY(b.genres)");
    }
    if let Some(id) = request.id {
        sql.push(" AND (b.parent_id=")
            .push_bind(id)
            .push(" OR b.parent_id IN (SELECT id FROM browse_item WHERE parent_id=")
            .push_bind(id)
            .push(" AND library_id=b.library_id))");
    }
}

async fn search_words(pool: &PgPool, query: &str) -> Result<(String, Vec<String>), ApiError> {
    if query.trim().is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let term: String = sqlx::query_scalar("SELECT browse_fold($1)")
        .bind(query)
        .fetch_one(pool)
        .await?;
    let mut words = term
        .split_whitespace()
        .map(|w| format!("%{w}%"))
        .collect::<Vec<_>>();
    if words.len() > 24 {
        return Err(invalid());
    }
    words.sort_by_key(|s| std::cmp::Reverse(s.len()));
    Ok((term, words))
}

impl Page {
    async fn queue_results(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let kinds = kinds(f.group.as_deref())?;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        if matches!(f.view, View::Shuffle)
            && f.group.as_deref() == Some("songs")
            && f.id.is_none()
            && f.offset == 0
            && f.genre.is_none()
            && f.q.trim().is_empty()
            && f.sort.is_none()
        {
            // Track IDs are random UUIDs. Seek from a new pivot, wrapping once,
            // and shuffle only the first playable window. The lateral check
            // keeps PostgreSQL from hashing every source on large mounts.
            let rows = sqlx::query_scalar(
                "SELECT id FROM (
                    SELECT candidate.id FROM (
                        (SELECT id FROM browse_item WHERE kind='track' AND library_id=ANY($1)
                         AND id >= $2 ORDER BY id)
                        UNION ALL
                        (SELECT id FROM browse_item WHERE kind='track' AND library_id=ANY($1)
                         AND id < $2 ORDER BY id)
                    ) candidate
                    CROSS JOIN LATERAL (
                        SELECT 1 FROM media_source s JOIN library_file file ON file.id=s.file_id
                        WHERE s.item_id=candidate.id AND file.missing_since IS NULL AND NOT file.retired
                        AND NOT (file.probe ? 'error') AND file.probe->>'encrypted' IS DISTINCT FROM 'true'
                        LIMIT 1
                    ) playable
                    LIMIT $3
                ) pool ORDER BY random() LIMIT $4")
                .bind(libs).bind(Uuid::new_v4()).bind(i64::from(limit)*3).bind(i64::from(limit))
                .fetch_all(pool).await?;
            self.put("results", rows);
            return Ok(());
        }
        if matches!(f.view, View::Playlist) {
            let name = f
                .list
                .as_deref()
                .filter(|s| !s.is_empty() && s.len() <= 160)
                .ok_or_else(invalid)?;
            let shuffle = f.sort.as_deref() == Some("shuffle");
            if shuffle && f.offset != 0 {
                return Err(invalid());
            }
            let mut rows: Vec<Uuid> = if name == "loved" {
                sqlx::query_scalar("SELECT id FROM (
                    SELECT DISTINCT ON (b.id) b.id,u.updated_at,u.loved_ordinal,u.row_id
                    FROM profile_entry u JOIN browse_item b ON b.id=u.item_id
                    WHERE u.account_id=$1 AND u.section='loved' AND b.library_id=ANY($2) AND b.kind='track'
                    ORDER BY b.id,u.updated_at DESC,u.loved_ordinal,u.row_id DESC
                   ) tracks ORDER BY CASE WHEN $5 THEN random() END,updated_at DESC,loved_ordinal,row_id DESC LIMIT $3 OFFSET $4")
                    .bind(user).bind(libs).bind(i64::from(limit+1)).bind(i64::from(f.offset)).bind(shuffle).fetch_all(pool).await?
            } else {
                sqlx::query_scalar("SELECT b.id FROM profile_entry u
                    CROSS JOIN LATERAL jsonb_array_elements_text(u.value->'tracks') WITH ORDINALITY t(item,n)
                    JOIN browse_item b ON b.id=split_part(t.item,'/',-1)::uuid
                    WHERE u.account_id=$1 AND u.section='playlists' AND u.key=$2 AND b.library_id=ANY($3) AND b.kind='track'
                    GROUP BY b.id ORDER BY CASE WHEN $6 THEN random() END,min(t.n) LIMIT $4 OFFSET $5")
                    .bind(user).bind(name).bind(libs).bind(i64::from(limit+1)).bind(i64::from(f.offset)).bind(shuffle).fetch_all(pool).await?
            };
            if rows.len() > limit as usize {
                rows.pop();
                self.next_offset = (!shuffle).then_some(f.offset + limit);
            }
            self.put("results", rows);
            return Ok(());
        }
        // Only a scoped shuffle reaches this path. Playlists and the fast
        // whole-library track shuffle have already returned.
        if !matches!(
            f.sort.as_deref(),
            None | Some("added" | "newest" | "oldest" | "title" | "rating" | "sequence")
        ) {
            return Err(invalid());
        }
        let (_, words) = search_words(pool, &f.q).await?;
        let mut builder = QueryBuilder::new("SELECT b.id FROM browse_item b");
        scope(&mut builder, libs, &kinds);
        restrict(&mut builder, f);
        if let Some(first) = words.first() {
            builder
                .push(" AND b.terms LIKE ")
                .push_bind(first)
                .push(" AND b.terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        builder.push(
            " AND (b.kind<>'track' OR EXISTS(
            SELECT FROM media_source ss JOIN library_file ff ON ss.file_id=ff.id
            WHERE ss.item_id=b.id AND ff.missing_since IS NULL AND NOT ff.retired
              AND NOT (ff.probe ? 'error') AND ff.probe->>'encrypted' IS DISTINCT FROM 'true'))
            ORDER BY random()",
        );
        builder
            .push(" LIMIT ")
            .push_bind(i64::from(limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(f.offset));
        let mut rows: Vec<Uuid> = builder.build_query_scalar().fetch_all(pool).await?;
        if rows.len() > limit as usize {
            rows.pop();
            self.next_offset = Some(f.offset + limit);
        }
        self.put("results", rows);
        Ok(())
    }
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "BrowseRevision")]
struct Revision {
    grants: String,
    content: String,
}

async fn fingerprint(pool: &PgPool, user: Uuid) -> Result<Revision, ApiError> {
    Ok(sqlx::query_as("SELECT
        md5(coalesce(string_agg(l.id::text,',' ORDER BY l.id),'')) AS grants,
        md5(coalesce(string_agg(concat_ws('|',l.id,l.name,l.scanned_at,
            (SELECT b.changed_at FROM browse_item b WHERE b.library_id=l.id ORDER BY b.changed_at DESC LIMIT 1)),
            ',' ORDER BY l.id),'')||coalesce((SELECT max(shelf_changed_at)::text FROM media_progress WHERE account_id=$1),'')
            ||coalesce((SELECT value::text FROM profile_entry WHERE account_id=$1 AND section='preferences' AND key='homeRows'),'')
            ||'|'||coalesce((SELECT revision::text FROM profile_revision WHERE account_id=$1 AND section='saved'),'')) AS content
        FROM library_access a JOIN library l ON l.id=a.library_id WHERE a.account_id=$1")
        .bind(user).fetch_one(pool).await?)
}
async fn revision(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Revision>, ApiError> {
    Ok(Json(fingerprint(&pool, session.user).await?))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ContinueVisibility {
    hidden: bool,
}

async fn set_continue(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(value): Json<ContinueVisibility>,
) -> Result<StatusCode, ApiError> {
    // Keep progress_at and the listening history cursor untouched.
    sqlx::query(
        "WITH target AS (
            SELECT b.id,b.kind,b.library_id,CASE WHEN b.kind IN ('tv','anime') THEN b.id ELSE s.parent_id END AS series
            FROM browse_item b JOIN library_access a USING(library_id)
            LEFT JOIN browse_item s ON b.kind='episode' AND s.kind='season' AND s.id=b.parent_id AND s.library_id=b.library_id
            WHERE b.id=$1 AND a.account_id=$2 AND b.kind IN ('movie','episode','book','audiobook','tv','anime')
        ), affected AS (
            SELECT id FROM target
            UNION ALL SELECT e.id FROM target t JOIN browse_item s ON s.parent_id=t.series AND s.library_id=t.library_id
              JOIN browse_item e ON e.parent_id=s.id AND e.kind='episode' AND e.library_id=t.library_id
        )
        UPDATE media_progress p SET continue_hidden=$3,
        shelf_changed_at=CASE WHEN p.continue_hidden<>$3 THEN now() ELSE p.shelf_changed_at END
        WHERE p.account_id=$2 AND p.item_id IN (SELECT id FROM affected) RETURNING p.item_id",
    )
    .bind(id)
    .bind(session.user)
    .bind(value.hidden)
    .fetch_one(&pool)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CatalogWatched {
    finished: bool,
    /// Limit an audiobook edit to this chapter.
    chapter_id: Option<Uuid>,
}

async fn watched(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<progress::ReturnItem>,
    Json(value): Json<CatalogWatched>,
) -> Result<axum::response::Response, ApiError> {
    let audiobook = bulk::is_audiobook(&pool, session.user, id).await?;
    let change = if audiobook {
        reading::watched(&pool, session.user, id, value.finished, value.chapter_id).await?
    } else {
        if value.chapter_id.is_some() {
            return Err(invalid());
        }
        bulk::apply(
            &pool,
            session.user,
            id,
            bulk::Scope::Catalog,
            value.finished,
        )
        .await?
    };
    progress::response(&pool, session.user, id, query, Some(change)).await
}

#[derive(Deserialize, Serialize, JsonSchema, sqlx::FromRow)]
struct PersonHit {
    id: String,
    name: String,
    photo: Option<String>,
    titles: i64,
}

impl Page {
    async fn person(&mut self, pool: &PgPool, libs: &[Uuid], f: &Browse) -> Result<(), ApiError> {
        let id = f
            .person
            .as_deref()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(invalid)?;
        let mut keys:Vec<Uuid>=sqlx::query_scalar("SELECT DISTINCT c.item_id,b.year FROM visible_credit c JOIN browse_item b ON b.id=c.item_id
            WHERE c.library_id=ANY($1) AND c.person=$2 ORDER BY b.year DESC NULLS LAST,c.item_id LIMIT 61 OFFSET $3")
            .bind(libs).bind(id).bind(i64::from(f.offset)).fetch_all(pool).await?;
        if keys.is_empty() {
            return Err(hidden());
        }
        if keys.len() > 60 {
            keys.pop();
            self.next_offset = Some(f.offset + 60);
        }
        self.put("results", keys);
        Ok(())
    }
}

// Shared links refer to catalog entities. Only map a link to a local title
// if this account can read it. Prefer one deterministic local copy.
async fn resolve_related(
    pool: &PgPool,
    libs: &[Uuid],
    details: &mut Value,
) -> Result<Vec<Uuid>, ApiError> {
    let mut ids = Vec::new();
    for field in ["related", "similar"] {
        let Some(links) = details.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let candidates: Vec<_> = links
            .iter()
            .filter_map(|l| Uuid::parse_str(l["id"].as_str()?).ok())
            .take(60)
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let local: std::collections::HashMap<Uuid, Uuid> = sqlx::query_as(
            "SELECT DISTINCT ON (m.entity_id) m.entity_id,b.id FROM metadata_item m
             JOIN browse_item b ON b.id::text=m.local_id
             WHERE m.entity_id=ANY($1) AND b.library_id=ANY($2) AND b.kind=ANY($3)
             ORDER BY m.entity_id,b.id",
        )
        .bind(candidates)
        .bind(libs)
        .bind(if field == "similar" {
            vec!["artist"]
        } else {
            vec!["movie", "tv", "anime"]
        })
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for link in links {
            if let Some(key) = link["id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .and_then(|id| local.get(&id))
            {
                link["owned"] = Value::String(key.to_string());
                if !ids.contains(key) {
                    ids.push(*key);
                }
            }
        }
    }
    Ok(ids)
}
