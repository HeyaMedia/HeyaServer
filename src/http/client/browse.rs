//! Server-owned shelves. Only hydrate the selected IDs and their ancestors.
//! The client can navigate the entire library without downloading the index.

// Few items have an edited year. Asking for the edit of each item would cost
// more than the rest of a list of every song.
mod copies;
pub(in crate::http) use copies::{left_out, left_out_titles};
mod dashboard;
mod detail;
mod filters;
mod home;
mod media;
mod playlist_files;
pub(super) use playlist_files::smart_songs;
mod plays;
mod recommend;
mod saved;
mod search;
mod smart;
mod sound;
mod start;
mod stats;
use super::*;
use crate::http::bulk;
pub(in crate::http) use smart::SmartRules;
use sqlx::{Postgres, QueryBuilder, types::Json as SqlJson};
use std::collections::{BTreeMap, HashSet};

const YEAR: &str = "b.year";
const DECADE: &str = concat!("(", "b.year", "/10*10)");
const COLLECTION_KEY: &str = "coalesce(l.collection_key,l.id::text)";
/// Leave out a collection `l` whose titles are all in one with viewing orders,
/// so that Star Wars is there once.
macro_rules! not_covered {
    () => {
        " AND l.id<>ALL(ARRAY(SELECT c.id FROM lists c WHERE c.type='collection'
            AND NOT EXISTS(SELECT FROM list_orders o WHERE o.list_id=c.id)
            AND EXISTS(SELECT FROM lists f WHERE f.type='collection'
              AND EXISTS(SELECT FROM list_orders o WHERE o.list_id=f.id)
              AND NOT EXISTS(SELECT FROM list_items i WHERE i.list_id=c.id
                AND NOT EXISTS(SELECT FROM list_items g WHERE g.list_id=f.id AND g.entity_id=i.entity_id)))))"
    };
}
use not_covered;
const DETAIL_LIMIT: u32 = 200;
/// Rows in a Home or dashboard section page that names no limit.
const SECTION_PAGE: u32 = 24;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(playlist_files::routes())
        .merge(plays::routes())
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
            "/v1/profile/stats",
            get_with(stats::read, |op| {
                protected(op)
                    .id("playStats")
                    .tag("Profile")
                    .summary("Summarize what the current account played")
                    .response::<200, Json<stats::Stats>>()
                    .response::<400, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/search/start",
            get_with(start::read, |op| {
                protected(op)
                    .id("searchStart")
                    .tag("Library")
                    .summary("Read what the empty search page shows")
                    .response::<200, Json<start::Start>>()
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
    /// Songs, or movies and series, picked by rules: a `list`, or `rules`.
    Smart,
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
    fn comparison(self) -> &'static str {
        match self {
            Self::Asc => ">",
            Self::Desc => "<",
        }
    }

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
    #[serde(skip)]
    copies: copies::Copies,
    /// The age limit of the viewer. It comes from the sign-in, never from the
    /// request.
    #[serde(skip)]
    age: crate::rights::Age,
    view: View,
    /// movies, tv, series, anime, video (movies, series and anime), music, albums, songs, books or audiobooks.
    /// Search also accepts episodes, collections, people, playlists and music_all.
    /// Omit the group for an overview across the library.
    group: Option<String>,
    library_id: Option<Uuid>,
    /// Detail item or optional artist/album for a queue.
    id: Option<Uuid>,
    q: String,
    /// A playlist or list. For the smart view, a smart playlist, a smart list or
    /// an automatic list: recently_added, recently_played or fresh.
    list: Option<String>,
    /// Smart view only: the rules as JSON, in the shape the page returns in `smart`.
    rules: Option<String>,
    person: Option<String>,
    genre: Option<String>,
    /// A movie or series keyword, compared without case.
    keyword: Option<String>,
    year: Option<i32>,
    decade: Option<i32>,
    content_rating: Option<String>,
    collection: Option<String>,
    country: Option<String>,
    studio: Option<String>,
    role: Option<CreditRole>,
    /// Library and shuffle views of songs: relaxed, happy, sad, aggressive,
    /// party, acoustic, electronic or instrumental.
    mood: Option<String>,
    /// The slowest tagged tempo, for the same song views.
    bpm_from: Option<i32>,
    /// The fastest tagged tempo, for the same song views.
    bpm_to: Option<i32>,
    filter: Option<String>,
    /// Library and saved views: combined filters as a JSON object, in the shape
    /// the first page returns in `filters`.
    filters: Option<String>,
    field: Option<FacetField>,
    #[serde(rename = "type")]
    row_type: Option<String>,
    /// Song lists support title, artist, album, year, duration and added.
    /// view=facets takes name (the default) or count, the largest first.
    /// The collections section takes count (the default), title, added or year.
    sort: Option<String>,
    order: Option<Direction>,
    seed: Option<i64>,
    /// Roulette only: the lowest primary rating, 0 to 100.
    min_rating: Option<u8>,
    /// Roulette only: the longest movie, in minutes. Series are never left out by length.
    max_minutes: Option<u32>,
    /// A Home or dashboard section ID: one page of that section from `offset`.
    section: Option<String>,
    /// Home only: load one part by itself. `outline` lists the rows without
    /// their titles, `banner` and `shell` hold what is around the rows, and a
    /// row's ID gives its first titles. An empty row has no section in the answer.
    part: Option<String>,
    limit: Option<u32>,
    offset: u32,
    /// Continue a catalog page after the last result from the prior page.
    after: Option<Uuid>,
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
    /// Titles of Home's album shelves from listening history.
    #[serde(skip)]
    headings: BTreeMap<&'static str, std::borrow::Cow<'static, str>>,
    libraries: Vec<Library>,
    genres: Vec<String>,
    next_offset: Option<u32>,
    /// How many entries of a linked playlist have no song here.
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_count: Option<usize>,
    /// Those of them that fall between the songs of this page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing: Vec<crate::services::links::MissingRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
    /// The length of a whole playlist, on its first page.
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    letters: Option<Vec<Letter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<LibraryOptions>,
    /// Home's pinned lists, in order.
    #[serde(skip)]
    pinned: Vec<home::PinnedRow>,
    /// The rules a smart view used.
    #[serde(skip_serializing_if = "Option::is_none")]
    smart: Option<smart::SmartRules>,
    /// The combined filters of a first page, with language codes normalized.
    #[serde(skip_serializing_if = "Option::is_none")]
    filters: Option<filters::LibraryFilters>,
}

#[derive(Deserialize, JsonSchema)]
struct Resolve {
    ids: Vec<Uuid>,
}

/// Songs in a fixed order, as `POST /v1/browse/resolve` gives them.
pub(in crate::http) struct Listed {
    /// The songs with their albums and artists.
    pub items: Vec<Item>,
    /// `results` has the songs in order.
    pub shelves: BTreeMap<String, Vec<Uuid>>,
    pub total: usize,
    pub duration_ms: i64,
}

pub(in crate::http) async fn listed_songs(
    pool: &PgPool,
    user: Uuid,
    ids: Vec<Uuid>,
) -> Result<Listed, ApiError> {
    let mut page = Page::default();
    page.shelves.insert("results".into(), ids);
    page.hydrate(pool, user, true, None, &copies::Copies::default())
        .await?;
    let songs: HashSet<Uuid> = page.shelves["results"].iter().copied().collect();
    let length = |item: &Item| item.duration_ms.filter(|_| songs.contains(&item.id));
    Ok(Listed {
        total: songs.len(),
        duration_ms: page.items.iter().filter_map(length).sum(),
        items: page.items,
        shelves: page.shelves,
    })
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
    page.hydrate(&pool, session.user, true, None, &copies::Copies::default())
        .await?;
    let mut libs: Vec<_> = page.items.iter().map(|item| item.library_id).collect();
    libs.sort_unstable();
    libs.dedup();
    check_grants(&pool, session.user, &libs).await?;
    Ok(Json(page))
}

fn kinds(group: Option<&str>) -> Result<Vec<&'static str>, ApiError> {
    Ok(match group.unwrap_or("all") {
        "movies" => vec!["movie"],
        "video" => vec!["movie", "tv", "anime"],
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

    async fn home(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<(), ApiError> {
        let wants = |id: &str| part.is_none_or(|part| part == id);
        // Hydration can return immediately for an empty library or a new account.
        self.put("featured", Vec::new());
        let kind = part.and_then(|part| home::NEWEST.iter().find(|row| row.0 == part));
        if wants("outline") || wants("shell") || kind.is_some() {
            self.totals
                .extend(catalog_totals(pool, libs, copies).await?);
        }
        if part == Some("outline") {
            return Ok(());
        }
        if part == Some("banner") {
            return self.home_banner(pool, user, libs, copies).await;
        }
        let kinds: Vec<&str> = match (kind, part) {
            (Some((_, kind)), _) => vec![kind],
            (None, Some("shell")) => vec!["artist"],
            (None, Some(_)) => vec![],
            // The shows of the whole page are ranked with the sidebar's.
            (None, None) => vec!["movie", "artist", "album", "book", "audiobook"],
        };
        if !kinds.is_empty() {
            // Independent limits keep even a library of hundreds of thousands of songs bounded.
            self.shelves
                .extend(home::newest(pool, libs, &kinds, copies.hidden(), 0, 16).await?);
        }
        // The parts do not build on each other, so they are read together: the
        // page then takes about as long as its slowest part. Each fills a page
        // of its own, which is added to this one.
        let history = home::HISTORY.split_at(4);
        let ((), picks, early, late, activity) = tokio::try_join!(
            async {
                if wants("shell") {
                    self.home_shell(pool, user, libs, copies, part.is_none())
                        .await?;
                }
                Ok::<_, ApiError>(())
            },
            Self::home_suggested(pool, user, libs, copies, part),
            Self::home_history(pool, user, libs, copies, part, history.0),
            Self::home_history(pool, user, libs, copies, part, history.1),
            Self::home_activity(pool, user, libs, copies, part),
        )?;
        for page in [picks, early, late, activity] {
            self.shelves.extend(page.shelves);
            self.totals.extend(page.totals);
            self.headings.extend(page.headings);
        }
        Ok(())
    }

    /// Home's suggestions and the best rated titles.
    async fn home_suggested(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        page.home_picks(pool, user, libs, copies, part).await?;
        if part.is_none_or(|part| part == "top-rated") {
            let (rated, top) = home::top_rated(pool, libs, copies.hidden(), 0, 16).await?;
            page.totals.insert("top".into(), rated);
            page.put("top", top);
        }
        Ok(page)
    }

    /// Some of Home's album shelves from listening history.
    async fn home_history(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
        shelves: &[(&str, media::MusicAlbumShelf)],
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        for (id, shelf) in shelves {
            if part.is_none_or(|part| part == *id)
                && let Some((title, ids, total)) =
                    shelf.preview(pool, user, libs, copies, 16).await?
            {
                let (key, _) = shelf.label();
                page.headings.insert(key, title);
                page.totals.insert(key.into(), total);
                page.put(key, ids);
            }
        }
        Ok(page)
    }

    /// What the account was watching, and what the banner can play.
    async fn home_activity(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        if part.is_none_or(|part| part == "watching") {
            page.home_continuing(pool, user, libs).await?;
        }
        if part.is_none() {
            page.home_playable(pool, libs, copies).await?;
            if let Some(choice) = home::banner_choice(pool, user).await? {
                page.banner_picks(pool, user, libs, copies, &choice).await?;
            }
        }
        Ok(page)
    }

    async fn home_continuing(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
    ) -> sqlx::Result<()> {
        let continuing =
            progress::continuing(pool, user, libs, &mut self.totals, &home::CONTINUE, 0, 24)
                .await?;
        self.put("continuing", continuing);
        Ok(())
    }

    /// Only the shelves that the account's banner choice looks at.
    async fn home_banner(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
    ) -> Result<(), ApiError> {
        match home::banner_choice(pool, user).await?.as_deref() {
            Some("off") => {}
            Some(choice @ ("tonight" | "music")) => {
                self.banner_picks(pool, user, libs, copies, choice).await?;
            }
            Some("for-you") => {
                self.home_picks(pool, user, libs, copies, Some("for-you"))
                    .await?;
                self.put("playable", Vec::new());
            }
            Some("new") => {
                let kinds = ["movie", "tv", "anime"];
                self.shelves
                    // Enough for five banner titles with a backdrop.
                    .extend(home::newest(pool, libs, &kinds, copies.hidden(), 0, 8).await?);
                self.put("playable", Vec::new());
            }
            _ => {
                self.home_continuing(pool, user, libs).await?;
                // Rated titles only fill a banner that progress cannot, and
                // reading them costs more than the rest of it.
                if self.shelves["continuing"].len() < 12 {
                    self.home_playable(pool, libs, copies).await?;
                } else {
                    self.put("playable", Vec::new());
                }
            }
        }
        Ok(())
    }

    /// What the sidebar and the library cards take from Home.
    async fn home_shell(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        newest_shows: bool,
    ) -> Result<(), ApiError> {
        let counts: Vec<(String, i64)> = sqlx::query_as(concat!(
            "SELECT 'saved_'||CASE WHEN b.kind IN ('series','season','episode') THEN 'tv' ELSE b.kind END,count(DISTINCT b.id)
             FROM lists l JOIN list_items m ON m.list_id=l.id JOIN entities b ON b.id=m.entity_id
             WHERE l.account_id=$1 AND l.type='saved' AND b.available AND b.library_id=ANY($2)",
            age_open!("b", "$1"),
            "GROUP BY 1"
        ))
        .bind(user)
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.totals.extend(counts);
        self.home_shows(pool, libs, copies.hidden(), newest_shows)
            .await?;
        let rows: Vec<(String, Vec<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT l.id::text,ARRAY(SELECT id FROM entities b WHERE b.available AND b.library_id=l.id{}
             AND b.kind=CASE l.kind WHEN 'movies' THEN 'movie' ELSE 'book' END
             ORDER BY b.added_at DESC,{} DESC NULLS LAST,b.id LIMIT 12)
             FROM libraries l WHERE l.removed_at IS NULL AND l.id=ANY($1)
             AND l.kind IN ('movies','books') ORDER BY l.name LIMIT 36",
            copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.shelves.extend(rows);
        let recent: Vec<Uuid> = sqlx::query_scalar(
            "SELECT b.id FROM entity_progress p JOIN entities b ON b.id=p.entity_id
             WHERE p.account_id=$1 AND b.available AND b.library_id=ANY($2) AND b.kind='track'
               -- Songs count in time, which lets `entity_progress_listened` answer.
               AND p.position_unit='ms' AND p.last_played_at IS NOT NULL
             ORDER BY p.last_played_at DESC,b.id LIMIT 24",
        )
        .bind(user)
        .bind(libs)
        .fetch_all(pool)
        .await?;
        let side: Vec<Uuid> = sqlx::query_scalar(
            "SELECT artist FROM (
                SELECT album.parent_id AS artist,r.pos
                FROM unnest($1::uuid[]) WITH ORDINALITY AS r(id,pos)
                JOIN entities t ON t.id=r.id AND t.available
                JOIN entities album ON album.id=t.parent_id AND album.available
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
        Ok(())
    }

    async fn home_playable(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        copies: &copies::Copies,
    ) -> sqlx::Result<()> {
        // Pending files get inspected at playback. For a series return one
        // actual episode, so opening Home never loads the entire episode guide.
        let features = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1){}
            AND b.kind IN ('movie','episode') AND EXISTS (
              SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
              WHERE s.entity_id=b.id AND f.status='ok')
            ORDER BY b.rating DESC NULLS LAST,{} DESC NULLS LAST,b.id LIMIT 12",
            copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.put("playable", features);
        Ok(())
    }

    async fn hydrate(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        resolve: bool,
        detail: Option<Uuid>,
        copies: &copies::Copies,
    ) -> Result<(), ApiError> {
        for ids in self.shelves.values_mut() {
            copies.unique(ids);
        }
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
            "SELECT DISTINCT k FROM entities x JOIN library_access g ON g.library_id=x.library_id AND g.account_id=$1
            JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL
            LEFT JOIN entities p ON p.id=x.parent_id AND p.available
            CROSS JOIN LATERAL unnest(ARRAY[x.id,p.id,p.parent_id]) k
            WHERE x.available AND x.id=ANY($2) AND k IS NOT NULL")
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
        copies.unique(&mut expanded);
        let mut items: Vec<Item> = sqlx::query_as(visible!("AND i.id=ANY($2)"))
            .bind(user)
            .bind(expanded)
            .fetch_all(pool)
            .await?;
        let facts = display::Facts::Of(detail);
        display::decorate_selection(pool, user, &mut items, true, facts, &mut selection).await?;
        copies.update(pool, &mut items).await?;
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
        // The `tonight` and `music` banners show their picks as they are.
        let picked = ["tonight", "music_banner"].into_iter().find_map(|key| {
            let mut ids = self.shelves.get(key)?.clone();
            if key == "tonight" {
                ids.retain(|id| {
                    items
                        .iter()
                        .any(|item| item.id == *id && item.playable != Some(false))
                });
            }
            Some(ids)
        });
        if let Some(picked) = picked {
            self.put("featured", picked);
        } else if self.shelves.contains_key("playable") {
            let records: std::collections::HashMap<_, _> =
                items.iter().map(|r| (r.id, r)).collect();
            let mut selected = Vec::new();
            for id in home::banner(pool, user, &self.shelves).await? {
                let Some(item) = records.get(&id).filter(|r| r.playable != Some(false)) else {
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
        self.mark_trailers(pool).await?;
        Ok(())
    }

    async fn detail(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(Value, Value), ApiError> {
        let id = f.id.ok_or_else(invalid)?;
        let mut target = QueryBuilder::new("SELECT ");
        target
            .push(BROWSE_KIND)
            .push(" FROM entities b WHERE b.available AND b.id=")
            .push_bind(id)
            .push(" AND b.library_id=ANY(")
            .push_bind(libs)
            .push(")");
        let kind: String = target.build_query_scalar().fetch_one(pool).await?;
        self.put("detail", vec![id]);
        if matches!(kind.as_str(), "book" | "audiobook") {
            self.reading_shelf(pool, libs, f, id, &kind).await?;
        }
        let (mut links, record) = crate::metadata::display_links(pool, id).await?;
        if matches!(kind.as_str(), "movie" | "tv" | "anime") {
            detail::catalog_links(pool, id, &mut links).await?;
        }
        let related = resolve_related(pool, libs, &f.copies, &mut links).await?;
        self.put("related", related);
        self.video_sections(pool, libs, f, &kind, &links).await?;
        if !matches!(
            kind.as_str(),
            "artist" | "album" | "tv" | "anime" | "season" | "episode"
        ) {
            return Ok((links, record));
        }
        let parent = if kind == "episode" {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT parent_id FROM entities WHERE id=$1 AND available",
            )
            .bind(id)
            .fetch_one(pool)
            .await?
        } else {
            id
        };
        let limit = if kind == "artist" { 100 } else { DETAIL_LIMIT };
        let mut children: Vec<Uuid> = sqlx::query_scalar(
            concat!("SELECT b.id FROM entities b
             LEFT JOIN music_tracks tr ON tr.id=b.id
             LEFT JOIN tv_seasons se ON se.id=b.id
             LEFT JOIN tv_episodes ep ON ep.id=b.id
             WHERE b.available AND b.parent_id=ANY($1) AND b.library_id=ANY($2) AND b.id NOT IN (SELECT unnest($5::uuid[]))
             ORDER BY CASE WHEN b.kind='album' THEN ", "b.year", " END DESC NULLS LAST,
                 tr.disc_number,coalesce(tr.track_number,se.season_number,ep.episode_number),b.display_title,b.id
             LIMIT $3 OFFSET $4"),
        )
        .bind(f.copies.members(parent)).bind(libs).bind(i64::from(limit + 1)).bind(i64::from(f.offset))
        .bind(f.copies.hidden())
        .fetch_all(pool).await?;
        if children.len() > limit as usize {
            children.pop();
            self.next_offset = Some(f.offset + limit);
        }
        if !children.is_empty() && matches!(kind.as_str(), "tv" | "anime" | "artist") {
            // Inline a single season only when it fits. Larger seasons have
            // their own paged view and need just one preview here.
            let single = kind != "artist" && children.len() == 1 && f.offset == 0;
            let roots: Vec<_> = children
                .iter()
                .flat_map(|id| f.copies.members(*id))
                .collect();
            let mut first: Vec<Uuid> = sqlx::query_scalar(
                "SELECT c.id FROM unnest($1::uuid[]) WITH ORDINALITY AS r(root,rank)
                 CROSS JOIN LATERAL (
                     SELECT b.id,tr.disc_number AS disc,coalesce(tr.track_number,ep.episode_number) AS number,
                            b.display_title AS title FROM entities b
                     LEFT JOIN music_tracks tr ON tr.id=b.id LEFT JOIN tv_episodes ep ON ep.id=b.id
                     WHERE b.available AND b.parent_id=root AND b.library_id=ANY($2) AND b.id NOT IN (SELECT unnest($4::uuid[]))
                     ORDER BY disc,number,title,b.id LIMIT $3
                 ) c ORDER BY r.rank,c.disc,c.number,c.title,c.id",
            )
            .bind(&roots).bind(libs).bind(if single { i64::from(DETAIL_LIMIT + 1) } else { 1 })
            .bind(f.copies.hidden())
            .fetch_all(pool).await?;
            if single && first.len() > DETAIL_LIMIT as usize {
                first.truncate(1);
            }
            self.put("previews", first);
        }
        self.put("children", children);
        Ok((links, record))
    }
}

/// Resolve the same album and recording IDs for playback as for browsing.
pub(in crate::http) async fn album_copies(
    pool: &PgPool,
    user: Uuid,
    album: Uuid,
) -> Result<(Vec<Uuid>, Vec<Uuid>), ApiError> {
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND l.kind='music'",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let request = Browse {
        view: View::Detail,
        id: Some(album),
        ..Browse::default()
    };
    let copies = copies::Copies::load(pool, &libraries, &request).await?;
    Ok((copies.members(album), copies.hidden().to_vec()))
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
    #[serde(skip_serializing_if = "Option::is_none")]
    genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bpm_from: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bpm_to: Option<i32>,
    sort: Option<String>,
    order: Option<String>,
    limit: u32,
    offset: u32,
}

/// A saved shuffle keeps its seed in the sort, as `shuffle:42`, so its next
/// pages continue the same random order.
fn shuffle_seed(sort: &str) -> Option<i64> {
    sort.strip_prefix("shuffle:")?
        .parse()
        .ok()
        .filter(|seed| (0..1 << 53).contains(seed))
}

impl SongPage {
    pub(in crate::http) fn bounded(&self, remaining: u32) -> Self {
        Self {
            limit: self.limit.min(remaining),
            ..self.clone()
        }
    }

    pub(in crate::http) fn valid(&self) -> bool {
        self.group == "songs"
            && (1..=100).contains(&self.limit)
            && (1..=10_000_000).contains(&self.offset)
            && self.sort.as_ref().is_none_or(|s| {
                s.len() <= 40
                    && (s != "shuffle")
                    && (!s.starts_with("shuffle:") || shuffle_seed(s).is_some())
            })
            && self
                .order
                .as_deref()
                .is_none_or(|s| matches!(s, "asc" | "desc"))
            && match self.view.as_str() {
                "playlist" => {
                    self.list
                        .as_ref()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 160)
                        && self.id.is_none()
                        && self.genre.is_none()
                        && self.mood.is_none()
                        && self.bpm_from.is_none()
                        && self.bpm_to.is_none()
                }
                "library" => {
                    self.list.is_none()
                        && self
                            .genre
                            .as_ref()
                            .is_none_or(|s| !s.is_empty() && s.len() <= 256)
                        && sound_values(self.mood.as_deref(), self.bpm_from, self.bpm_to)
                }
                _ => false,
            }
    }
}

#[cfg(test)]
mod song_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn song_queue_round_trips_genre_and_sort() {
        let parse = |value| serde_json::from_value::<SongPage>(value).unwrap();
        let query = json!({
            "view": "library", "group": "songs", "genre": "Pop Rock", "sort": "album",
            "order": "desc", "limit": 60, "offset": 60,
        });
        let cursor = parse(query.clone());
        assert!(cursor.valid());
        let input: Browse =
            serde_json::from_value(serde_json::to_value(cursor.bounded(20)).unwrap()).unwrap();
        assert_eq!(input.genre.as_deref(), Some("Pop Rock"));
        assert_eq!(input.sort.as_deref(), Some("album"));
        assert_eq!(input.order.map(Direction::sql), Some(" DESC"));
        assert_eq!((input.limit, input.offset), (Some(20), 60));

        let mut playlist = query;
        playlist["view"] = json!("playlist");
        playlist["list"] = json!("loved");
        assert!(!parse(playlist.clone()).valid());
        playlist.as_object_mut().unwrap().remove("genre");
        assert!(parse(playlist.clone()).valid());
        for (sort, valid) in [
            ("shuffle:42", true),
            ("shuffle", false),
            ("shuffle:", false),
            ("shuffle:-1", false),
            ("shuffle:x", false),
        ] {
            playlist["sort"] = json!(sort);
            assert_eq!(parse(playlist.clone()).valid(), valid, "{sort}");
        }
    }

    #[test]
    fn song_sort_accepts_the_six_column_keys() {
        for (sort, order) in [
            ("title", " ASC"),
            ("artist", " ASC"),
            ("album", " ASC"),
            ("year", " DESC"),
            ("duration", " DESC"),
            ("added", " DESC"),
        ] {
            assert!(song_sort(sort).is_some(), "{sort}");
            assert_eq!(song_order(sort).sql(), order, "{sort}");
        }
        assert!(song_sort("shuffle").is_none());
        assert!(song_sort("sequence").is_none());
    }
}

pub(in crate::http) async fn queue_page(
    pool: &PgPool,
    user: Uuid,
    cursor: &SongPage,
) -> Result<(Vec<Uuid>, Option<SongPage>), ApiError> {
    if !cursor.valid() {
        return Err(invalid());
    }
    let mut input: Browse =
        serde_json::from_value(serde_json::to_value(cursor).map_err(ApiError::unavailable)?)
            .map_err(|_| invalid())?;
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND l.kind='music' AND ($2::uuid IS NULL OR g.library_id=$2)",
    )
    .bind(user)
    .bind(cursor.library_id)
    .fetch_all(pool)
    .await?;
    if libraries.is_empty() {
        return Err(hidden());
    }
    if let Some(id) = cursor.id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM entities WHERE id=$1 AND available
            AND kind IN ('artist','album') AND library_id=ANY($2)",
        )
        .bind(id)
        .bind(&libraries)
        .fetch_one(pool)
        .await?;
    }
    let mut page = Page::default();
    input.seed = input.sort.as_deref().and_then(shuffle_seed);
    if input.seed.is_some() {
        if matches!(input.view, View::Library) {
            input.view = View::Shuffle;
            input.sort = None;
        } else {
            input.sort = Some("shuffle".into());
        }
    }
    input.copies = copies::Copies::load(pool, &libraries, &input).await?;
    match input.view {
        View::Shuffle => page.queue_results(pool, user, &libraries, &input).await?,
        View::Library => page.library_page(pool, user, &libraries, &input).await?,
        View::Playlist => page.queue_results(pool, user, &libraries, &input).await?,
        _ => return Err(invalid()),
    }
    check_grants(pool, user, &libraries).await?;
    let next = page
        .next_offset
        .filter(|&n| n > cursor.offset && n <= 10_000_000)
        .map(|offset| SongPage {
            offset,
            ..cursor.clone()
        });
    Ok((page.shelves.remove("results").unwrap_or_default(), next))
}

impl Browse {
    fn sound_filtered(&self) -> bool {
        self.mood.is_some() || self.bpm_from.is_some() || self.bpm_to.is_some()
    }

    fn sound_valid(&self) -> bool {
        sound_values(self.mood.as_deref(), self.bpm_from, self.bpm_to)
    }
}

fn sound_values(mood: Option<&str>, from: Option<i32>, to: Option<i32>) -> bool {
    mood.is_none_or(sound::is_mood)
        && [from, to]
            .into_iter()
            .flatten()
            .all(|bpm| (0..=1000).contains(&bpm))
        && from.zip(to).is_none_or(|(from, to)| from <= to)
}

/// The mood and tempo filters of a song view.
fn sound_filters(sql: &mut QueryBuilder<Postgres>, f: &Browse) {
    if let Some(mood) = &f.mood {
        sql.push(" AND ");
        sound::mood_condition(sql, mood);
    }
    if f.bpm_from.is_some() || f.bpm_to.is_some() {
        sql.push(" AND ");
        sound::tempo_condition(sql, f.bpm_from, f.bpm_to);
    }
}

use crate::rights::age_open;

async fn browse(
    session: Session,
    State(pool): State<PgPool>,
    Query(f): Query<Browse>,
) -> Result<Json<BrowseResponse>, ApiError> {
    if f.q.len() > 256
        || f.offset > 10_000_000
        || f.genre.as_ref().is_some_and(|v| v.len() > 256)
        || f.keyword.as_ref().is_some_and(|v| v.len() > 256)
        || (f.after.is_some()
            && (f.offset != 0 || !matches!(f.view, View::Library | View::Saved | View::Search)))
        || (f.filters.is_some() && !matches!(f.view, View::Library | View::Saved))
        || (f.sound_filtered()
            && !(f.group.as_deref() == Some("songs")
                && matches!(f.view, View::Library | View::Shuffle)))
        || !f.sound_valid()
    {
        return Err(invalid());
    }
    let user = session.user;
    let may_see_activity = session.rights.permissions.may_see_activity;
    let age = session.rights.age;
    let mut page = Page::default();
    let allowed: Vec<Uuid> = if matches!(f.view, View::Dashboard) {
        page.revision = Some(fingerprint(&pool, user).await?);
        page.libraries = dashboard::libraries(&pool, user, &f, age).await?;
        page.libraries.iter().map(|l| l.id).collect()
    } else if matches!(f.view, View::Home) {
        page.revision = Some(fingerprint(&pool, user).await?);
        // Only the outline and the whole page show how many titles a library
        // has. The other parts are asked many at once and need their names.
        let counted = f.section.is_none() && f.part.as_deref().is_none_or(|p| p == "outline");
        page.libraries = if counted {
            libraries(session, State(pool.clone())).await?.0
        } else {
            named_libraries(&pool, user).await?
        };
        page.libraries.iter().map(|l| l.id).collect()
    } else {
        sqlx::query_scalar(
            "SELECT a.library_id FROM library_access a JOIN libraries l ON l.id=a.library_id
             WHERE a.account_id=$1 AND l.removed_at IS NULL",
        )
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
    let mut f = f;
    f.age = age;
    // An open page of a person who was joined into another keeps working.
    if matches!(f.view, View::Person)
        && let Some(id) = f.person.as_deref().and_then(|id| Uuid::parse_str(id).ok())
    {
        f.person = Some(crate::http::people::kept(&pool, id).await?.to_string());
    }
    // The rules say which copies to merge.
    if matches!(f.view, View::Smart) {
        let rules = smart::SmartRules::of(&pool, user, &f).await?;
        if let Some(group) = rules.group() {
            f.group = Some(group.into());
        }
        page.smart = Some(rules);
    }
    // What nobody has started tells what others have started.
    if matches!(f.view, View::Shuffle)
        && f.filter.as_deref() == Some("unwatched_everyone")
        && !may_see_activity
    {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "activity_not_allowed"));
    }
    f.copies = copies::Copies::load(&pool, &libs, &f).await?;
    let mut links = None;
    match f.view {
        View::Facets => {
            let facets = facet_page(&pool, user, &libs, &f).await?;
            check_grants(&pool, user, &libs).await?;
            return Ok(Json(BrowseResponse::Facets(facets)));
        }
        View::Home if f.section.is_some() => page.home_section(&pool, user, &libs, &f).await?,
        View::Home => {
            let part = f.part.as_deref();
            let (pinned, ()) = tokio::try_join!(
                home::pinned_lists(&pool, user, &libs, &f.copies, part),
                page.home(&pool, user, &libs, &f.copies, part),
            )?;
            page.put_pinned(pinned);
        }
        View::Dashboard if f.section.is_some() => {
            page.dashboard_section(&pool, user, &libs, &f).await?
        }
        View::Dashboard => page.dashboard(&pool, user, &libs, &f).await?,
        View::Shuffle
            if matches!(
                f.filter.as_deref(),
                Some("unwatched" | "unwatched_everyone")
            ) =>
        {
            page.put(
                "results",
                dashboard::roulette(&pool, user, &libs, &f).await?,
            )
        }
        View::Detail => links = Some(page.detail(&pool, &libs, &f).await?),
        View::Person => page.person(&pool, &libs, &f).await?,
        View::Search => page.search(&pool, user, &libs, &f).await?,
        View::Lists => page.list_cards(&pool, user, &libs, &f).await?,
        View::Music => page.music(&pool, user, &libs, &f).await?,
        View::Library | View::Saved => {
            if matches!(f.view, View::Library)
                && f.filters.is_none()
                && f.group.as_deref() == Some("albums")
                && let Some(shelf) = f.sort.as_deref().and_then(media::MusicAlbumShelf::from_key)
            {
                page.music_album_section(&pool, user, &libs, &f, shelf)
                    .await?;
            } else {
                page.library_page(&pool, user, &libs, &f).await?;
            }
        }
        View::Smart => page.smart_page(&pool, user, &libs, &f).await?,
        View::Shuffle | View::Playlist => page.queue_results(&pool, user, &libs, &f).await?,
    }
    let detail = f.id.filter(|_| matches!(f.view, View::Detail));
    page.hydrate(&pool, user, false, detail, &f.copies).await?;
    page.mark_arrivals(&pool, &libs, &f).await?;
    if page.next_cursor.is_some() {
        page.next_cursor = page
            .shelves
            .get("results")
            .and_then(|ids| ids.last())
            .copied();
    }
    if matches!(f.view, View::Dashboard) {
        page.finish_dashboard();
    } else if matches!(f.view, View::Home) && f.section.is_none() {
        page.home = Some(page.home_layout(&pool, user, f.part.as_deref()).await?);
        if f.part.as_deref().is_some_and(|part| part != "outline") {
            page.libraries.clear();
        }
    }
    if f.section.is_some() {
        page.libraries.clear();
    }
    if let Some((links, record)) = links {
        let row = page
            .items
            .iter_mut()
            .find(|row| Some(row.id) == f.id)
            .ok_or_else(hidden)?;
        super::video_neighbors(&pool, user, row).await?;
        if matches!(row.kind.as_str(), "movie" | "episode") {
            display::video_versions(&pool, user, row, &f.copies.members(row.id)).await?;
        }
        // Batched catalog fields already include local overview overrides.
        super::display::apply(row, &record, &Value::Null);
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
            "SELECT c.entity_id,c.role,jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
                'person',p.id,'name',p.name,'photo',p.photo,'character',c.character,'job',c.job,
                'department',c.department)) ORDER BY c.ordinal,p.name,p.id)
             FROM credits c JOIN people p ON p.id=c.person_id
             WHERE c.entity_id=ANY($1) AND p.id=$2 GROUP BY c.entity_id,c.role",
        )
        .bind(ids)
        .bind(Uuid::parse_str(person).map_err(|_| invalid())?)
        .fetch_all(&pool)
        .await?;
        for (key, section, mut entries) in roles {
            super::credit_portraits(&mut entries);
            if let Some(item) = page.items.iter_mut().find(|i| i.id == key) {
                item.display.details[&section] = entries;
            }
        }
        page.items.sort_by_key(|i| std::cmp::Reverse(i.year));
    }
    if page.libraries.is_empty() {
        check_grants(&pool, user, &libs).await?;
    } else {
        let libraries: Vec<_> = page.libraries.iter().map(|l| l.id).collect();
        check_grants(&pool, user, &libraries).await?;
    }
    Ok(Json(BrowseResponse::Library(Box::new(page))))
}

/// The account's libraries in the order of `libraries`, without their counts.
async fn named_libraries(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Library>> {
    sqlx::query_as(
        "SELECT l.id,l.name,l.kind,0::bigint AS roots FROM library_access g
         JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL ORDER BY l.name",
    )
    .bind(user)
    .fetch_all(pool)
    .await
}

async fn check_grants(pool: &PgPool, user: Uuid, libs: &[Uuid]) -> Result<(), ApiError> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT count(*)=cardinality($2::uuid[]) FROM library_access a
         JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL
         WHERE a.account_id=$1 AND a.library_id=ANY($2)",
    )
    .bind(user)
    .bind(libs)
    .fetch_one(pool)
    .await?;
    if allowed { Ok(()) } else { Err(hidden()) }
}

/// Copies of one title in several libraries count once, as the lists show them.
async fn catalog_totals(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
) -> sqlx::Result<Vec<(String, i64)>> {
    // Series are few, and only their record tells which are anime. The kept
    // counts know nothing of ages, so an account with a limit counts every
    // video title itself.
    let counted_live = if copies.age_limited() {
        "('series','movie','season','episode')"
    } else {
        "('series')"
    };
    let age = copies.age_condition("b");
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT kind,sum(n)::bigint FROM (
            SELECT kind,items AS n FROM library_counts
            WHERE kind NOT IN {counted_live} AND library_id=ANY($1)
            UNION ALL
            SELECT kind,-1 FROM entity_copies WHERE kind NOT IN {counted_live} AND entity_id=ANY($2)
         ) counted GROUP BY kind HAVING sum(n)>0
         UNION ALL SELECT {BROWSE_KIND},count(*) FROM entities b
         WHERE b.kind IN {counted_live} AND b.available AND b.library_id=ANY($1){age}
           AND b.id NOT IN (SELECT unnest($2::uuid[]))
         GROUP BY 1"
    )))
    .bind(libs)
    .bind(copies.hidden())
    .fetch_all(pool)
    .await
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
    Network,
    /// Series status, such as Ended.
    Status,
    Resolution,
    Hdr,
    VideoCodec,
    AudioCodec,
    AudioLanguage,
    SubtitleLanguage,
    /// Songs only: moods from sound analysis.
    Mood,
    /// Songs only: bands of the tagged tempo.
    Tempo,
}

const CREDIT_ROLE: &str = "CASE
    WHEN c.role='cast' THEN 'actor'
    WHEN c.role='crew' AND lower(c.job) IN ('director','co-director','creator') THEN 'director'
    WHEN c.role='crew' AND (lower(c.department)='writing' OR lower(c.job) IN ('writer','screenplay','story','teleplay')) THEN 'writer'
    WHEN c.role='crew' AND lower(c.job) LIKE '%producer%' THEN 'producer' END";
const CONTENT_RATING: &str = crate::metadata::RATING;
// Each covers a whole library: one set per check, not one lookup per title.
const HAS_YEAR: &str = "b.year IS NOT NULL";
const HAS_CONTENT_RATING: &str = crate::metadata::RATED;
const FIELD_AVAILABILITY: &[(&str, &str)] = &[
    (
        "genre",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='genre' AND octet_length(value)<=2500)",
    ),
    ("year", HAS_YEAR),
    ("decade", HAS_YEAR),
    (
        "country",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='country')",
    ),
    (
        "studio",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='studio')",
    ),
    ("content_rating", HAS_CONTENT_RATING),
    (
        "network",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='network')",
    ),
    (
        "status",
        "EXISTS(SELECT FROM tv_series t WHERE t.id=b.id AND t.status<>'')",
    ),
    (
        "collection",
        "EXISTS(SELECT FROM list_items m JOIN lists l ON l.id=m.list_id
         WHERE m.entity_id=b.id AND l.type='collection' AND l.name IS NOT NULL)",
    ),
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

#[derive(sqlx::FromRow)]
struct Counted {
    #[sqlx(flatten)]
    value: FacetValue,
    total: i64,
}

#[derive(Default, Serialize, JsonSchema)]
struct FacetPage {
    values: Vec<FacetValue>,
    next_offset: Option<u32>,
    /// How many values there are, for the fields that are counted whole. Absent
    /// past the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<i64>,
    /// Mood and tempo facets: the songs in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    songs: Option<i64>,
    /// Mood and tempo facets: the songs in scope that have a value.
    #[serde(skip_serializing_if = "Option::is_none")]
    measured: Option<i64>,
}

// Catalog kind `series` remains `tv` or `anime` in the browse API.
const BROWSE_KIND: &str = "CASE WHEN b.kind='series' THEN CASE WHEN EXISTS (
    SELECT FROM tv_series s WHERE s.id=b.id AND s.anime) THEN 'anime' ELSE 'tv' END
    ELSE b.kind END";

fn scope(sql: &mut QueryBuilder<Postgres>, libs: &[Uuid], kinds: &[&str], copies: &copies::Copies) {
    sql.push(" WHERE b.available")
        .push(copies.age_condition("b"))
        .push(" AND b.library_id=");
    if let [library] = libs {
        sql.push_bind(*library);
    } else {
        sql.push("ANY(").push_bind(libs).push(")");
    }
    let tv = kinds.contains(&"tv");
    let anime = kinds.contains(&"anime");
    let entity_kinds: Vec<_> = kinds
        .iter()
        .copied()
        .filter(|kind| !matches!(*kind, "tv" | "anime"))
        .chain((tv || anime).then_some("series"))
        .map(str::to_owned)
        .collect();
    sql.push(" AND b.kind=");
    if entity_kinds.len() == 1 {
        sql.push_bind(entity_kinds.into_iter().next().unwrap());
    } else {
        sql.push("ANY(").push_bind(entity_kinds).push(")");
    }
    if tv != anime {
        sql.push(" AND (b.kind<>'series' OR ");
        if tv {
            sql.push("NOT ");
        }
        sql.push("EXISTS(SELECT FROM tv_series s WHERE s.id=b.id AND s.anime))");
    }
}

async fn facet_page(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    f: &Browse,
) -> Result<FacetPage, ApiError> {
    let field = f.field.ok_or_else(invalid)?;
    let kinds = kinds(f.group.as_deref())?;
    let limit = f.limit.unwrap_or(60).clamp(1, 100);
    if matches!(field, FacetField::Mood | FacetField::Tempo) {
        if kinds != ["track"] {
            return Err(invalid());
        }
        let tempo = matches!(field, FacetField::Tempo);
        return sound::facets(pool, user, libs, tempo, f).await;
    }
    if filters::stream_field(field) {
        return filters::stream_facets(pool, libs, &kinds, field, f).await;
    }
    let (id, label, join, role) = match field {
        FacetField::Genre => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='genre' AND octet_length(v.value)<=2500",
            None,
        ),
        FacetField::Year => (
            concat!("b.year", "::text"),
            concat!("b.year", "::text"),
            "",
            None,
        ),
        FacetField::Decade => (
            concat!("(", "b.year", "/10*10)::text"),
            concat!("(", "b.year", "/10*10)::text||'s'"),
            "",
            None,
        ),
        FacetField::ContentRating => (
            "certification.value",
            "certification.value",
            CONTENT_RATING,
            None,
        ),
        FacetField::Collection => (
            COLLECTION_KEY,
            "l.name",
            concat!(
                " JOIN list_items m ON m.entity_id=b.id JOIN lists l ON l.id=m.list_id AND l.type='collection'",
                not_covered!()
            ),
            None,
        ),
        FacetField::Country => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='country'",
            None,
        ),
        FacetField::Studio => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='studio'",
            None,
        ),
        FacetField::Network => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='network'",
            None,
        ),
        FacetField::Status => (
            "nullif(t.status,'')",
            "t.status",
            " JOIN tv_series t ON t.id=b.id",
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
                "p.id::text",
                "p.name",
                " JOIN credits c ON c.entity_id=b.id JOIN people p ON p.id=c.person_id",
                Some(role),
            )
        }
    };
    let by_count = match f.sort.as_deref() {
        None | Some("name") => false,
        Some("count") => true,
        Some(_) => return Err(invalid()),
    };
    let single = join.is_empty() || matches!(field, FacetField::Genre);
    let mut sql = QueryBuilder::new("SELECT id,label,count,count(*) OVER () AS total FROM (");
    let tv = kinds.contains(&"tv");
    let anime = kinds.contains(&"anime");
    // The genres of a half a million songs are counted as they change. The kept
    // counts know neither ages nor which series are anime.
    let kept = matches!(field, FacetField::Genre) && !f.copies.age_limited() && tv == anime;
    if kept {
        kept_genres(&mut sql, libs, &kinds, &f.copies);
    } else if single {
        sql.push(
            "SELECT id,min(label) AS label,
                sum(CASE WHEN shown IS NULL THEN count ELSE 1 END)::bigint AS count FROM (",
        );
    }
    if !kept {
        sql.push("SELECT ");
        sql.push(id)
            .push(" AS id,min(")
            .push(label)
            .push(") AS label,");
        // Copies of one title count once, as the lists show them.
        let (mut copies, mut shown) = f.copies.pairs();
        if single {
            // One row for each item (and genre, which no item lists twice), so only copies and the titles in their place
            // need a comparison. The rest are counted as they come.
            let titles: std::collections::BTreeSet<Uuid> = shown.iter().copied().collect();
            copies.extend(&titles);
            shown.extend(&titles);
            sql.push("copy.shown,count(*)");
        } else {
            sql.push("count(DISTINCT coalesce(copy.shown,b.id))");
        }
        sql.push(" AS count FROM entities b")
            .push(join)
            .push(" LEFT JOIN unnest(")
            .push_bind(copies)
            .push("::uuid[],")
            .push_bind(shown)
            .push("::uuid[]) AS copy(id,shown) ON copy.id=b.id");
        scope(&mut sql, libs, &kinds, &f.copies);
        sql.push(" AND ")
            .push(id)
            .push(" IS NOT NULL AND ")
            .push(label)
            .push(" IS NOT NULL");
        if matches!(field, FacetField::ContentRating) {
            // Few items have one. Start from those.
            sql.push(" AND ").push(HAS_CONTENT_RATING);
        }
        if let Some(role) = role {
            sql.push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id());
        }
        if single {
            // Counting distinct titles directly would sort every item first.
            sql.push(" GROUP BY 1,copy.shown) parts GROUP BY id) facet_counts");
        } else {
            sql.push(" GROUP BY 1) facet_counts");
        }
    }
    if !f.q.trim().is_empty() {
        sql.push(" WHERE strpos(");
        fold_sql(&mut sql, "label");
        sql.push(",heya_search_fold(").push_bind(&f.q).push("))>0");
    }
    sql.push(" ORDER BY ");
    let years = matches!(field, FacetField::Year | FacetField::Decade);
    // People are listed by their number of titles either way.
    if by_count || role.is_some() {
        sql.push("count DESC,");
    }
    if years {
        sql.push("id::int DESC,");
    }
    fold_sql(&mut sql, "label");
    sql.push(" COLLATE \"C\",label,id LIMIT ")
        .push_bind(i64::from(limit + 1))
        .push(" OFFSET ")
        .push_bind(i64::from(f.offset));
    let mut tx = pool.begin().await?;
    if !kept && matches!(field, FacetField::Genre) && kinds == ["track"] {
        // The planner expects a third of the genre rows and leaves the workers idle.
        sqlx::raw_sql(
            "SET LOCAL parallel_setup_cost=0; SET LOCAL parallel_tuple_cost=0.01;
             SET LOCAL min_parallel_index_scan_size=0",
        )
        .execute(&mut *tx)
        .await?;
    }
    let counted: Vec<Counted> = sql.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let total = counted.first().map(|row| row.total);
    let mut values: Vec<FacetValue> = counted.into_iter().map(|row| row.value).collect();
    let next_offset = (values.len() > limit as usize).then_some(f.offset + limit);
    values.truncate(limit as usize);
    Ok(FacetPage {
        values,
        next_offset,
        total,
        ..FacetPage::default()
    })
}

/// Join the title `b` of each row of `$of` by its ID. With the scope in the
/// same step, the planner read the whole library for each of the rows.
macro_rules! title_of {
    ($of:literal) => {
        concat!(
            " CROSS JOIN LATERAL (SELECT * FROM entities x WHERE x.id=",
            $of,
            ".entity_id OFFSET 0) b"
        )
    };
}

/// The catalog kinds behind the kinds of a browse request.
fn entity_kinds(kinds: &[&str]) -> Vec<String> {
    kinds
        .iter()
        .map(|kind| match *kind {
            "tv" | "anime" => "series".to_owned(),
            kind => kind.to_owned(),
        })
        .collect()
}

/// The genre facet from `genre_counts`: id, label and count of each.
fn kept_genres(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) {
    sql.push(
        "SELECT id,id AS label,sum(n)::bigint AS count FROM (
            SELECT genre AS id,items AS n FROM genre_counts WHERE library_id=ANY(",
    )
    .push_bind(libs.to_vec())
    .push(") AND kind=ANY(")
    .push_bind(entity_kinds(kinds))
    .push(")");
    // Copies of one title count once: take off all but one of each.
    let (mut ids, mut shown) = copies.pairs();
    if !ids.is_empty() {
        let titles: std::collections::BTreeSet<Uuid> = shown.iter().copied().collect();
        ids.extend(&titles);
        shown.extend(&titles);
        sql.push(
            " UNION ALL SELECT v.value,count(DISTINCT copy.shown)-count(*) FROM unnest(",
        )
        .push_bind(ids)
        .push("::uuid[],")
        .push_bind(shown)
        .push(
            "::uuid[]) AS copy(id,shown) JOIN entities b ON b.id=copy.id
             JOIN entities_details v ON v.entity_id=b.id AND v.key='genre' AND octet_length(v.value)<=2500",
        );
        scope(sql, libs, kinds, copies);
        sql.push(" GROUP BY v.value");
    }
    sql.push(") parts GROUP BY id HAVING sum(n)>0) facet_counts");
}

macro_rules! available_sources {
    () => {
        " FROM (
            SELECT m.file_id FROM entity_files m WHERE m.entity_id=b.id
            UNION ALL
            SELECT m.file_id FROM entities child
            LEFT JOIN entities episode ON b.kind='series' AND episode.parent_id=child.id AND episode.available
            JOIN entity_files m ON m.entity_id=coalesce(episode.id,child.id)
            WHERE b.kind IN ('series','season') AND child.parent_id=b.id AND child.available
        ) sources JOIN library_files f ON f.id=sources.file_id AND f.status='ok'"
    };
}

macro_rules! embedded_video {
    () => {
        " JOIN file_streams s ON s.file_id=f.id AND s.kind='video' AND s.source='embedded'
          LEFT JOIN library_files_details picture ON picture.file_id=f.id AND picture.ordinal=s.stream_index
            AND picture.key='probe_stream_attached_pic' AND picture.value='true'"
    };
}

macro_rules! container_bitrate {
    () => {
        " JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_format_bit_rate' AND d.ordinal=0"
    };
}

// The partial indexes in 0002 identify the few streams that can contribute a
// flag. Resolve those once, then use membership for both counts and filtering.
// Only the title key can sit on a stream of another kind, so titles come from
// the audio streams.
fn media_flags(sql: &mut QueryBuilder<Postgres>, libs: &[Uuid], atmos_only: bool) {
    sql.push(
        concat!(
            "media_evidence AS MATERIALIZED (
            SELECT file_id,
                CASE key WHEN 'probe_stream_hdr10plus' THEN 'hdr10_plus'
                         WHEN 'probe_stream_profile' THEN 'atmos'
                         ELSE 'dolby_vision' END AS flag
            FROM library_files_details
            WHERE (key='probe_stream_dv_profile'
               OR (key='probe_stream_codec_tag_string' AND value IN ",
            crate::library::probe::dolby_vision_tags!(),
            ")
               OR (key='probe_stream_hdr10plus' AND value='true')
               OR (key IN ('probe_stream_profile','probe_stream_tag_title') AND value ILIKE '%atmos%'))
              AND key<>'probe_stream_tag_title'
            UNION
            SELECT file_id,'atmos' FROM file_streams
            WHERE source='embedded' AND kind='audio' AND title ILIKE '%atmos%'
        ), media_flags AS MATERIALIZED (
            SELECT h.flag, unnest(CASE
                WHEN e.kind='episode' AND p.available THEN ARRAY[e.id,p.id,p.parent_id]
                WHEN e.kind='season' AND NOT EXISTS (
                    SELECT FROM entities child WHERE child.parent_id=e.id AND child.available
                ) THEN ARRAY[e.id,e.parent_id]
                ELSE ARRAY[e.id] END) AS entity_id
            FROM media_evidence h
            -- One file at a time: the planner expected many and read every link.
            CROSS JOIN LATERAL (SELECT m.entity_id FROM library_files f
                JOIN entity_files m ON m.file_id=f.id
                WHERE f.id=h.file_id AND f.status='ok' AND f.library_id=ANY("
        ),
    )
    .push_bind(libs)
    .push(
        ") OFFSET 0) m
            JOIN entities e ON e.id=m.entity_id AND e.available
            LEFT JOIN entities p ON p.id=e.parent_id AND p.kind='season'",
    )
    .push(if atmos_only {
        " WHERE h.flag='atmos')"
    } else {
        ")"
    });
}

const UNWATCHED: &str = "h.state IS NULL AND b.kind IN ('movie','series','season','episode','book','audiobook','track')";
const QUICK_FILTERS: &[(&str, &str)] = &[
    ("unwatched", UNWATCHED),
    ("in_progress", "h.state='in_progress'"),
    ("watched", "h.state='watched'"),
    ("uhd", "b.uhd"),
    ("hdr", "b.hdr"),
    (
        "dolby_vision",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='dolby_vision')",
    ),
    (
        "hdr10_plus",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='hdr10_plus')",
    ),
    (
        "atmos",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='atmos')",
    ),
    (
        "unmatched",
        "b.id IN (SELECT entity_id FROM entity_metadata
         WHERE match_state IN ('needs_review','no_match'))",
    ),
    ("duplicates", "b.several_files"),
];
const SORT_FIELDS: &[(&str, &str)] = &[
    ("title", "b.sort_title"),
    ("year", YEAR),
    ("release", "b.release_date"),
    ("rating", "b.rating"),
    ("critic_rating", "b.critic_rating"),
    ("audience_rating", "b.audience_rating"),
    ("content_rating", "certification.value"),
    ("duration", "b.duration_ms"),
    ("progress", "h.progress"),
    ("added", "b.added_at"),
    ("viewed", "h.viewed"),
    ("resolution", "video.height"),
    ("bitrate", BITRATE),
];
const SONG_ARTIST: &str = "(SELECT a.sort_title FROM entities album
    JOIN entities a ON a.id=album.parent_id AND a.kind='artist'
    WHERE album.id=b.parent_id AND a.library_id=b.library_id)";

// These keys match the subtitle and release columns in a track row.
/// The year of a song in a query that joins its album as `song_album`.
const SONG_YEAR: &str = concat!(
    "coalesce(extract(year FROM song_album.release_date)::integer,",
    "song_album.year",
    ")"
);

fn song_sort(sort: &str) -> Option<&'static str> {
    match sort {
        "artist" => Some(SONG_ARTIST),
        "album" => Some("(SELECT album.sort_title FROM entities album WHERE album.id=b.parent_id)"),
        "year" => Some(concat!(
            "(SELECT coalesce(extract(year FROM album.release_date)::integer,",
            "album.year",
            ") FROM entities album WHERE album.id=b.parent_id)"
        )),
        "title" | "duration" | "added" => SORT_FIELDS
            .iter()
            .find_map(|&(id, key)| (id == sort).then_some(key)),
        _ => None,
    }
}

fn song_order(sort: &str) -> Direction {
    match sort {
        "title" | "artist" | "album" => Direction::Asc,
        _ => Direction::Desc,
    }
}

const VIDEO_SORT: &str = concat!(
    " LEFT JOIN LATERAL (SELECT max(s.height) AS height",
    available_sources!(),
    embedded_video!(),
    " WHERE picture.file_id IS NULL) video ON true"
);
const BITRATE: &str = concat!(
    "(SELECT max(d.value::numeric)",
    available_sources!(),
    container_bitrate!(),
    ")"
);

#[derive(Deserialize, Serialize, JsonSchema)]
struct Letter {
    letter: String,
    offset: i64,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
struct FilterCount {
    id: String,
    count: i64,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
struct LibraryType {
    id: String,
    label: String,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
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
        activity AS (SELECT p.entity_id AS item_id, b.parent_id,b.kind,b.library_id,
        CASE WHEN p.finished OR b.kind='track' THEN 'watched' ELSE 'in_progress' END state,
        CASE WHEN p.finished OR b.kind='track' THEN 1.0
        WHEN p.position_unit='percent' THEN p.position::double precision/100
        WHEN p.position_unit='page' THEN (
            SELECT least(1.0,p.position::double precision/nullif(d.value::bigint,0))
            FROM entities_details d WHERE d.entity_id=b.id AND d.key='pages' AND d.value ~ '^[1-9][0-9]{0,9}$'
            ORDER BY d.ordinal LIMIT 1)
        WHEN p.position_unit='ms' AND b.duration_ms>0 THEN
            least(1.0,p.position::double precision/b.duration_ms)
        END progress, CASE WHEN b.kind='track' THEN coalesce(p.last_played_at,p.updated_at)
            ELSE p.updated_at END viewed
        FROM entity_progress p JOIN entities b ON b.id=p.entity_id CROSS JOIN viewer v
        WHERE p.account_id=v.account_id AND b.available AND b.kind<>'series'")
        .push(crate::rights::age_open!("b", "v.account_id"))
        .push("
        -- A song has no place; its history is that it was played.
        AND (p.finished OR p.reading_progression>0
            OR CASE WHEN b.kind='track' THEN p.play_count>0 ELSE p.position>0 END)
        AND b.library_id=ANY(")
        .push_bind(libs).push(")), ");
    if series {
        sql.push(
            "roots AS (
            SELECT DISTINCT r.id,r.library_id,
                CASE WHEN t.anime THEN 'anime' ELSE 'tv' END AS kind FROM activity a
            JOIN entities s ON s.id=a.parent_id AND s.available AND s.kind='season'
            JOIN entities r ON r.id=s.parent_id AND r.available
            JOIN tv_series t ON t.id=r.id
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
    if kinds.contains(&"season") {
        sql.push(
            " UNION ALL SELECT s.id,
            CASE WHEN count(*) FILTER(WHERE a.state='watched')=n.total THEN 'watched' ELSE 'in_progress' END,
            sum(a.progress)/n.total,max(a.viewed)
            FROM activity a JOIN entities s ON s.id=a.parent_id AND s.available AND s.kind='season'
            CROSS JOIN LATERAL (SELECT count(*) total FROM entities e
                WHERE e.parent_id=s.id AND e.available AND e.kind='episode') n
            WHERE a.kind='episode' GROUP BY s.id,n.total",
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
    copies: &copies::Copies,
) -> Result<(LibraryOptions, Vec<String>), ApiError> {
    let mut sql = QueryBuilder::new("");
    start_history(&mut sql, user, libs, kinds);
    sql.push(", ");
    // Songs, albums and artists have no credits, picture, studio or network.
    let music = kinds
        .iter()
        .all(|kind| matches!(*kind, "track" | "album" | "artist"));
    // Only songs hold files in music, and Atmos is all they can have of these.
    media_flags(&mut sql, libs, music);
    // Each question has a query of its own. A count starts from the few items
    // that can match, and whether there is any item stops at the first.
    sql.push(
        ", kinds AS (SELECT array_agg(kind) AS found FROM (SELECT NULL::text AS kind WHERE false",
    );
    for kind in kinds {
        sql.push(" UNION ALL SELECT ")
            .push_bind(*kind)
            .push(" WHERE EXISTS(SELECT FROM entities b");
        scope(&mut sql, libs, &[*kind], copies);
        sql.push(")");
    }
    // Asked once, for the filters and for the sorts. Start from the rated
    // titles: asked of each title, a library without any rating compared every
    // song with every rating.
    sql.push(") k), has_rating AS (SELECT EXISTS(SELECT FROM (")
        .push(crate::metadata::RATED_IDS)
        .push(") rated ")
        .push(title_of!("rated"));
    scope(&mut sql, libs, kinds, copies);
    sql.push(
        ") AS found)
        SELECT coalesce(kinds.found,'{}') kinds, ARRAY[",
    );
    for (at, (id, condition)) in QUICK_FILTERS.iter().enumerate() {
        if at > 0 {
            sql.push(",");
        }
        let from = match *id {
            "unwatched" | "uhd" | "hdr" | "dolby_vision" | "hdr10_plus" if music => {
                sql.push("0::bigint");
                continue;
            }
            "atmos" if music && !kinds.contains(&"track") => {
                sql.push("0::bigint");
                continue;
            }
            "unwatched" => "entities b LEFT JOIN history h ON h.item_id=b.id",
            "in_progress" | "watched" => "history h JOIN entities b ON b.id=h.item_id",
            "unmatched" => {
                sql.push(
                    // Look up the few that wait, instead of reading every title.
                    "(SELECT count(*) FROM (SELECT entity_id FROM entity_metadata
                        WHERE match_state IN ('needs_review','no_match') OFFSET 0) m ",
                );
                sql.push(title_of!("m"));
                scope(&mut sql, libs, kinds, copies);
                sql.push(")");
                continue;
            }
            _ => "entities b",
        };
        sql.push("(SELECT count(*) FROM ").push(from);
        scope(&mut sql, libs, kinds, copies);
        sql.push(" AND (").push(*condition).push("))");
    }
    sql.push("]::bigint[] counts, array_remove(ARRAY[");
    let any = |sql: &mut QueryBuilder<Postgres>, id: &'static str, from: &str, condition: &str| {
        if condition == HAS_CONTENT_RATING {
            sql.push("CASE WHEN (SELECT found FROM has_rating");
        } else {
            sql.push("CASE WHEN EXISTS(SELECT FROM ").push(from);
            scope(sql, libs, kinds, copies);
            sql.push(" AND (").push(condition).push(")");
        }
        sql.push(") THEN ").push_bind(id).push(" END,");
    };
    for (id, condition) in FIELD_AVAILABILITY {
        // The list of genres below answers this one.
        if *id == "genre" {
            continue;
        }
        if music
            && matches!(
                *id,
                "country" | "studio" | "network" | "status" | "collection"
            )
        {
            continue;
        }
        any(&mut sql, id, "entities b", condition);
    }
    if !music {
        for role in CREDIT_ROLES {
            sql.push("CASE WHEN EXISTS(SELECT FROM entities b JOIN credits c ON c.entity_id=b.id");
            scope(&mut sql, libs, kinds, copies);
            sql.push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id())
                .push(") THEN ")
                .push_bind(role.id())
                .push(" END,");
        }
    }
    sql.push("NULL],NULL) fields, array_remove(ARRAY[");
    for (id, expression) in SORT_FIELDS {
        match *id {
            "resolution" | "bitrate" => {
                // Only songs hold files in music, and none of it has a picture.
                if music && (*id == "resolution" || !kinds.contains(&"track")) {
                    continue;
                }
                sql.push("CASE WHEN (SELECT ");
                let sources = if *id == "resolution" {
                    concat!(
                        embedded_video!(),
                        " WHERE picture.file_id IS NULL AND s.height IS NOT NULL"
                    )
                } else {
                    container_bitrate!()
                };
                stream_sort_option(&mut sql, libs, kinds, sources, "found", copies);
                sql.push(") THEN ").push_bind(*id).push(" END,");
            }
            "year" => any(&mut sql, id, "entities b", HAS_YEAR),
            "content_rating" => any(&mut sql, id, "entities b", HAS_CONTENT_RATING),
            _ => {
                let from = if expression.starts_with("h.") {
                    "history h JOIN entities b ON b.id=h.item_id"
                } else {
                    "entities b"
                };
                any(&mut sql, id, from, &format!("{expression} IS NOT NULL"));
            }
        }
    }
    sql.push("CASE WHEN kinds.found IS NOT NULL THEN 'random' END],NULL) sorts, ");
    let kept = !copies.age_limited() && kinds.contains(&"tv") == kinds.contains(&"anime");
    if kept {
        sql.push("ARRAY(SELECT genre FROM genre_counts WHERE library_id=ANY(")
            .push_bind(libs.to_vec())
            .push(") AND kind=ANY(")
            .push_bind(entity_kinds(kinds))
            .push(
                ") GROUP BY genre HAVING sum(items)>0 ORDER BY genre LIMIT 100) genres FROM kinds",
            );
    } else if music {
        // Music shares few genres. Step from one name to the next in the index,
        // instead of reading the genres of every song or album.
        let step = |sql: &mut QueryBuilder<Postgres>, after: &str| {
            sql.push("SELECT g.value FROM entities_details g JOIN entities b ON b.id=g.entity_id");
            scope(sql, libs, kinds, copies);
            sql.push(" AND g.key='genre' AND g.key IN ('genre','tmdb','imdb') AND octet_length(g.value)<=2500")
                .push(after)
                .push(" ORDER BY g.value LIMIT 1");
        };
        sql.push("ARRAY(WITH RECURSIVE names AS ((");
        step(&mut sql, "");
        sql.push(") UNION ALL SELECT (");
        step(&mut sql, " AND g.value>names.value");
        sql.push(
            ") FROM names WHERE names.value IS NOT NULL)
              SELECT value FROM names WHERE value IS NOT NULL LIMIT 100) genres FROM kinds",
        );
    } else {
        sql.push(
            "ARRAY(SELECT DISTINCT value FROM (SELECT g.value FROM entities b
              JOIN entities_details g ON g.entity_id=b.id AND g.key='genre' AND octet_length(g.value)<=2500",
        );
        scope(&mut sql, libs, kinds, copies);
        // Video has few genres. Start from its titles.
        sql.push(" OFFSET 0) g ORDER BY value LIMIT 100) genres FROM kinds");
    }
    // A generic plan over many filter expressions can spend more time compiling
    // LLVM code than reading the catalog. Keep the setting local to this query.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    let LibraryAvailability {
        kinds: present,
        counts,
        fields,
        mut sorts,
        genres,
    } = sql.build_query_as().fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let mut fields = fields;
    if !genres.is_empty() {
        fields.insert(0, "genre".into());
    }
    // A library with video heights has probed streams to filter on.
    if kinds
        .iter()
        .all(|kind| matches!(*kind, "movie" | "tv" | "anime"))
        && sorts.iter().any(|sort| sort == "resolution")
    {
        fields.extend(
            [
                "resolution",
                "hdr",
                "video_codec",
                "audio_codec",
                "audio_language",
                "subtitle_language",
            ]
            .map(String::from),
        );
    }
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

fn stream_sort_option(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    match_sources: &str,
    alias: &str,
    copies: &copies::Copies,
) {
    sql.push("EXISTS(SELECT FROM entities b");
    scope(sql, libs, kinds, copies);
    sql.push(" AND EXISTS(SELECT")
        .push(available_sources!())
        .push(match_sources)
        .push(")) AS ")
        .push(alias);
}

fn library_filters(
    sql: &mut QueryBuilder<Postgres>,
    f: &Browse,
    quick: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(condition) = quick {
        sql.push(" AND (").push(condition).push(")");
    }
    for (column, value) in [(YEAR, f.year), (DECADE, f.decade)] {
        if let Some(value) = value {
            sql.push(" AND ").push(column).push("=").push_bind(value);
        }
    }
    if let Some(value) = f.content_rating.as_deref() {
        if value.is_empty() || value.len() > 256 {
            return Err(invalid());
        }
        sql.push(" AND certification.value=")
            .push_bind(value.to_owned());
    }
    if let Some(value) = &f.collection {
        if value.is_empty() || value.len() > 2500 {
            return Err(invalid());
        }
        sql.push(
            " AND EXISTS(SELECT FROM list_items m JOIN lists l ON l.id=m.list_id
                WHERE m.entity_id=b.id AND l.type='collection' AND ",
        )
        .push(COLLECTION_KEY)
        .push("=")
        .push_bind(value.to_owned())
        .push(")");
    }
    for (key, value) in [
        ("genre", &f.genre),
        ("country", &f.country),
        ("studio", &f.studio),
    ] {
        if let Some(value) = value {
            if value.is_empty() || value.len() > 256 {
                return Err(invalid());
            }
            if key == "genre" && f.group.as_deref() == Some("songs") {
                song_genre_filter(sql, value);
            } else {
                detail_filter(sql, key, value);
            }
        }
    }
    if let Some(value) = &f.keyword {
        if value.is_empty() || value.len() > 256 {
            return Err(invalid());
        }
        keyword_filter(sql, value);
    }
    match (f.person.as_deref(), f.role) {
        (Some(person), Some(role)) => {
            let id = Uuid::parse_str(person).map_err(|_| invalid())?;
            sql.push(" AND EXISTS (SELECT FROM credits c WHERE c.entity_id=b.id AND c.person_id=")
                .push_bind(id)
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
        parent_filter(sql, f.copies.members(id));
    }
    sound_filters(sql, f);
    Ok(())
}

fn detail_filter(sql: &mut QueryBuilder<Postgres>, key: &'static str, value: &str) {
    sql.push(" AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=b.id AND d.key=");
    if key == "genre" {
        sql.push("'genre' AND octet_length(d.value)<=2500");
    } else {
        sql.push_bind(key);
    }
    if key == "genre" {
        sql.push(" AND d.value=heya_genre(")
            .push_bind(value.to_owned())
            .push("))");
    } else {
        sql.push(" AND d.value=")
            .push_bind(value.to_owned())
            .push(")");
    }
}

fn keyword_filter(sql: &mut QueryBuilder<Postgres>, keyword: &str) {
    sql.push(
        " AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=b.id AND d.key='keyword'
            AND lower(d.value)=lower(",
    )
    .push_bind(keyword.to_owned())
    .push("))");
}

fn song_genre_filter(sql: &mut QueryBuilder<Postgres>, genre: &str) {
    // From the genre to its songs: asking each song reads the whole library. A
    // song has it itself, from its album or from the album's artist. A union of
    // the three took twice as long for a large genre.
    let tagged = |sql: &mut QueryBuilder<Postgres>| {
        sql.push(
            "SELECT d.entity_id FROM entities_details d
                WHERE d.key='genre' AND octet_length(d.value)<=2500 AND d.value=heya_genre(",
        )
        .push_bind(genre.to_owned())
        .push(")");
    };
    sql.push(" AND (b.id=ANY(ARRAY(");
    tagged(sql);
    sql.push(")) OR b.parent_id=ANY(ARRAY(");
    tagged(sql);
    sql.push(")) OR b.parent_id=ANY(ARRAY(SELECT album.id FROM entities album WHERE album.parent_id IN (");
    tagged(sql);
    sql.push("))))");
}

fn parent_filter(sql: &mut QueryBuilder<Postgres>, ids: Vec<Uuid>) {
    sql.push(" AND b.parent_id IN (SELECT unnest(")
        .push_bind(ids.clone())
        .push(") UNION SELECT p.id FROM entities p WHERE p.available AND p.parent_id=ANY(")
        .push_bind(ids)
        .push("))");
}

const SONGS_BY_ARTIST: &str = " FROM entities song_artist
    CROSS JOIN LATERAL (SELECT a.id FROM entities a
        WHERE a.parent_id=song_artist.id AND a.kind='album' AND a.available OFFSET 0) song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";
const SONGS_BY_ALBUM: &str = " FROM entities song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";

type Totals = (Option<i64>, Option<SqlJson<Vec<Letter>>>);

/// How many titles a whole group has, and where each letter starts.
async fn whole_totals(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&'static str],
    copies: &copies::Copies,
    letters: Option<Direction>,
) -> Result<Totals, ApiError> {
    let mut sql = QueryBuilder::new(
        "WITH matches AS NOT MATERIALIZED (SELECT b.sort_title AS sort_key FROM entities b",
    );
    scope(&mut sql, libs, kinds, copies);
    if !copies.hidden().is_empty() {
        sql.push(" AND b.id NOT IN (SELECT unnest(")
            .push_bind(copies.hidden())
            .push("))");
    }
    sql.push(")");
    if let Some(order) = letters {
        letter_offsets(&mut sql, order);
        sql.push(" SELECT ");
        letter_totals(&mut sql, order);
    } else {
        sql.push(" SELECT count(*),NULL::jsonb FROM matches");
    }
    Ok(sql.build_query_as().fetch_one(pool).await?)
}

/// One row per letter gives the total and offsets without ranking or
/// materializing each match. Digits and signs before the letters are all "#".
fn letter_offsets(sql: &mut QueryBuilder<Postgres>, order: Direction) {
    let pick = match order {
        Direction::Asc => "min",
        Direction::Desc => "max",
    };
    sql.push(
        // Fold the few first characters, not one for each title.
        ", firsts AS (SELECT left(sort_key,1) AS first,count(*) AS n,",
    )
    .push(pick)
    .push(
        "(sort_key) AS key FROM matches GROUP BY 1), initials AS (
        SELECT CASE WHEN first COLLATE \"default\" ~ '^[[:alpha:]]'
                THEN upper(first COLLATE \"default\")
            WHEN first<'a' THEN '#' END letter,
            sum(n) n,",
    )
    .push(pick)
    .push(
        // A symbol that sorts among or after the letters has no letter of its
        // own, but counts in the offsets of those that follow it.
        "(key) first_key FROM firsts GROUP BY 1,
            CASE WHEN first COLLATE \"default\" !~ '^[[:alpha:]]' AND first>='a' THEN first END),
        offsets AS (SELECT letter,n,first_key,
            (sum(n) OVER (ORDER BY first_key",
    )
    .push(order.sql())
    .push(")-n)::bigint AS row_offset FROM initials)");
}

fn letter_totals(sql: &mut QueryBuilder<Postgres>, order: Direction) {
    sql.push(
        "coalesce((SELECT sum(n)::bigint FROM offsets),0),
        coalesce((SELECT jsonb_agg(jsonb_build_object('letter',letter,'offset',row_offset)
            ORDER BY first_key",
    )
    .push(order.sql())
    .push(") FROM offsets WHERE letter IS NOT NULL),'[]'::jsonb)");
}

type LibraryRows = (
    Vec<Uuid>,
    Option<i64>,
    Option<SqlJson<Vec<Letter>>>,
    Option<SqlJson<Vec<saved::GroupCount>>>,
    bool,
);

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
        if visible.iter().any(|kind| matches!(*kind, "tv" | "anime")) {
            visible.extend(["season", "episode"]);
        }
        let sort = f
            .sort
            .as_deref()
            .unwrap_or(if matches!(f.view, View::Library) {
                "title"
            } else {
                "newest"
            });
        let song_key = if !saved && group == ["track"] {
            song_sort(sort)
        } else {
            None
        };
        // An artist's songs: the chart's in its order, then the others as in
        // "sequence", the newest release first.
        let popular = match (sort, f.id) {
            ("popular", Some(artist)) if !saved && group == ["track"] => {
                Some(music_artist::popular(pool, user, artist).await?)
            }
            ("popular", _) => return Err(invalid()),
            _ => None,
        };
        let order = f.order.unwrap_or_else(|| {
            if popular.is_some() {
                return Direction::Asc;
            }
            if song_key.is_some() {
                return song_order(sort);
            }
            match sort {
                "title" | "artist" | "content_rating" | "oldest" | "manual" => Direction::Asc,
                _ => Direction::Desc,
            }
        });
        let sort_key = match (song_key, sort) {
            // A join, since a lookup for each of a few hundred thousand songs takes long.
            (Some(SONG_ARTIST), _) => "song_artist.sort_title",
            (Some(_), "album") => "song_album.sort_title",
            (Some(_), "year") => SONG_YEAR,
            (Some(key), _) => key,
            (_, "manual") if named.is_some() => "member.position",
            (_, "artist") if !saved && group == ["album"] => {
                "ARRAY[(SELECT a.sort_title FROM entities a WHERE a.id=b.parent_id AND a.kind='artist'),b.sort_title]"
            }
            (_, "newest" | "oldest") => YEAR,
            (_, "sequence") => "album.year",
            (_, "popular") => "ARRAY[coalesce(array_position(",
            (_, "random") => "hashtextextended(b.id::text,",
            (_, "plays") => "coalesce(listens.plays,0)",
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
        // Music and books keep their single filters.
        if f.filters.is_some()
            && !saved
            && matches!(
                f.group.as_deref(),
                Some("music" | "albums" | "songs" | "books" | "audiobooks")
            )
        {
            return Err(invalid());
        }
        let combined = f
            .filters
            .as_deref()
            .map(filters::LibraryFilters::parse)
            .transpose()?
            .unwrap_or_default();
        let words = search_words(pool, &f.q).await?.1;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        let first = f.offset == 0 && f.after.is_none();
        let letters = first && sort == "title";
        let history = sort_key.starts_with("h.")
            || quick.is_some_and(|condition| condition.starts_with("h."))
            || combined.needs_history();
        let sequence = sort == "sequence" || popular.is_some();
        if sequence && f.after.is_some() {
            return Err(invalid());
        }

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
        if matches!(
            f.filter.as_deref(),
            Some("dolby_vision" | "hdr10_plus" | "atmos")
        ) || combined.needs_flags()
        {
            media_flags(&mut sql, libs, false);
            sql.push(", ");
        }
        if combined.needs_streams() {
            combined.stream_matches(&mut sql, libs, roots, &f.copies);
        }
        if sort == "plays" {
            sql.push("listens AS (")
                .push(include_str!("music_counts.sql"))
                .push("), ");
        }
        if saved {
            saved::members(&mut sql, user, named.as_ref());
        }
        let filtered = !words.is_empty()
            || quick.is_some()
            || f.genre.is_some()
            || f.keyword.is_some()
            || f.year.is_some()
            || f.decade.is_some()
            || f.country.is_some()
            || f.studio.is_some()
            || f.collection.is_some()
            || f.person.is_some()
            || f.sound_filtered()
            || f.content_rating.is_some()
            || f.filters.is_some();
        let merge_hits = !saved && !f.copies.hidden().is_empty() && filtered;
        // A whole group in some order. Its totals are read apart, and its page
        // in the order of an index where there is one.
        let whole = !saved
            && !filtered
            && !history
            && !sequence
            && sort != "plays"
            && f.id.is_none()
            && f.role.is_none();
        // The indexes start with the library, so each has an order of its own.
        let by_library = whole && libs.len() > 1;
        sql.push(if saved {
            "visible AS ("
        } else if merge_hits {
            "raw_matches AS ("
        } else {
            "matches AS NOT MATERIALIZED ("
        })
        .push("SELECT b.id,");
        // The planner expects far fewer songs behind a parent than there are, and
        // would sort them all. So the page is told to walk down from the parents.
        let (from, top) = match (song_key.is_some() && whole, sort) {
            (true, "artist") => (SONGS_BY_ARTIST, "song_artist"),
            (true, "album" | "year") => (SONGS_BY_ALBUM, "song_album"),
            _ => (" FROM entities b", "b"),
        };
        if by_library {
            sql.push(top).push(".library_id,");
        }
        if saved {
            sql.push(saved::KIND).push(" AS kind,");
        }
        // Added goes by what arrived, as the Home rows do.
        if sort == "added" && !saved && home::by_arrival(&selected) {
            home::arrival_key(&mut sql, order, f.copies.hidden());
        } else {
            sql.push(sort_key);
        }
        if sort == "random" {
            sql.push_bind(f.seed.unwrap_or_default()).push(")");
        }
        if let Some(ids) = popular {
            sql.push_bind(ids)
                .push("::uuid[],b.id),2147483647)::bigint,-coalesce(album.year,0)]");
        }
        sql.push(" AS sort_key");
        if saved && first {
            sql.push(",")
                .push(YEAR)
                .push(" IS NOT NULL AS has_year,b.rating IS NOT NULL AS has_rating,")
                .push(saved::COVER)
                .push(" AS art");
        }
        if sequence {
            sql.push(",b.parent_id,tr.disc_number AS disc,tr.track_number AS number");
        }
        sql.push(from);
        if top == "b" && song_key.is_some() && matches!(sort, "artist" | "album" | "year") {
            sql.push(
                " JOIN entities song_album ON song_album.id=b.parent_id AND song_album.available
                    AND song_album.kind='album' AND song_album.library_id=b.library_id",
            );
        }
        if top == "b" && sort_key == "song_artist.sort_title" {
            sql.push(
                " JOIN entities song_artist ON song_artist.id=song_album.parent_id
                    AND song_artist.available
                    AND song_artist.kind='artist' AND song_artist.library_id=b.library_id",
            );
        }
        if sort == "content_rating" || f.content_rating.is_some() || combined.needs_certification()
        {
            sql.push(CONTENT_RATING);
        }
        if sort == "resolution" {
            sql.push(VIDEO_SORT);
        }
        if saved {
            sql.push(" JOIN saved_members member ON member.id=b.id");
        }
        if sort == "plays" {
            sql.push(" LEFT JOIN listens ON listens.id=b.id");
        }
        if history {
            sql.push(" LEFT JOIN history h ON h.item_id=b.id");
        }
        if sequence {
            sql.push(
                " LEFT JOIN music_tracks tr ON tr.id=b.id
                LEFT JOIN entities album ON album.id=b.parent_id AND album.available",
            );
        }
        scope(&mut sql, libs, roots, &f.copies);
        if top != "b" {
            sql.push(" AND ")
                .push(top)
                .push(".available AND ")
                .push(top)
                .push(".kind=")
                .push(if sort == "artist" {
                    "'artist'"
                } else {
                    "'album'"
                })
                .push(" AND ")
                .push(top)
                .push(".library_id=ANY(")
                .push_bind(libs)
                .push(")");
        }
        library_filters(&mut sql, f, quick)?;
        combined.apply(&mut sql);
        if !merge_hits && !f.copies.hidden().is_empty() {
            sql.push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(f.copies.hidden())
                .push("))");
        }
        if !words.is_empty() {
            sql.push(" AND b.search_terms LIKE ")
                .push_bind(&words[0])
                .push(" AND b.search_terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        if sequence {
            sql.push(" AND (b.kind<>'track' OR EXISTS(SELECT FROM entity_files m JOIN library_files f ON f.id=m.file_id
                WHERE m.entity_id=b.id AND f.status='ok'))");
        }
        sql.push(")");
        if merge_hits {
            f.copies.group_matches(&mut sql, false, false, sequence);
        }
        if saved {
            sql.push(", matches AS (SELECT * FROM visible WHERE kind=ANY(")
                .push_bind(&selected)
                .push("))");
        }
        if let Some(after) = f.after {
            sql.push(", anchor AS (SELECT id,sort_key FROM matches WHERE id=")
                .push_bind(after)
                .push(")");
        }
        if letters && !whole {
            letter_offsets(&mut sql, order);
        }
        let end = i64::from(f.offset) + i64::from(limit) + 1;
        sql.push(" SELECT ARRAY(SELECT page.id FROM ");
        if by_library {
            sql.push("unnest(").push_bind(libs).push(
                "::uuid[]) library(id) CROSS JOIN LATERAL (
                    SELECT page.id,page.sort_key FROM matches page",
            );
        } else {
            sql.push("matches page");
        }
        if f.after.is_some() {
            if matches!(sort, "title" | "added" | "random" | "plays") {
                // Fetch the boundary once. A join can turn the cursor into a
                // filter applied to every preceding row of an ordered index.
                sql.push(if by_library {
                    " WHERE page.library_id=library.id AND (page.sort_key,page.id) "
                } else {
                    " WHERE (page.sort_key,page.id) "
                })
                .push(order.comparison())
                .push(" (SELECT sort_key,id FROM anchor)");
            } else {
                sql.push(" CROSS JOIN anchor a WHERE ");
                if by_library {
                    sql.push("page.library_id=library.id AND ");
                }
                seek_after(&mut sql, order, |sql| {
                    sql.push("page.id ").push(order.comparison()).push(" a.id");
                });
            }
        } else if by_library {
            sql.push(" WHERE page.library_id=library.id");
        }
        let ordered = |sql: &mut QueryBuilder<Postgres>| {
            sql.push(" ORDER BY page.sort_key").push(order.sql());
            if !matches!(sort, "title" | "added" | "random") {
                sql.push(" NULLS LAST");
            }
            sql.push(",");
            if sequence {
                sql.push("parent_id,disc,number,");
            }
            sql.push("page.id").push(order.sql());
        };
        ordered(&mut sql);
        if by_library {
            sql.push(" LIMIT ").push_bind(end).push(") page");
            ordered(&mut sql);
        }
        sql.push(" LIMIT ")
            .push_bind(i64::from(limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(f.offset))
            .push("),");
        if whole {
            sql.push("NULL::bigint,NULL::jsonb");
        } else if letters {
            letter_totals(&mut sql, order);
        } else if first {
            sql.push("(SELECT count(*) FROM matches),NULL::jsonb");
        } else {
            sql.push("NULL::bigint,NULL::jsonb");
        }
        if saved && first {
            sql.push(", (SELECT coalesce(jsonb_agg(g),'[]'::jsonb) FROM (
                SELECT coalesce(kind,'all') AS kind,count(*) AS total,
                       bool_or(has_year) AS has_year,bool_or(has_rating) AS has_rating,
                       (array_agg(art ORDER BY sort_key")
                .push(order.sql()).push(" NULLS LAST,id").push(order.sql())
                .push("))[1] AS cover FROM visible GROUP BY GROUPING SETS ((kind),()) HAVING count(*)>0) g)");
        } else {
            sql.push(", NULL::jsonb");
        }
        sql.push(if f.after.is_some() {
            ",EXISTS(SELECT FROM anchor)"
        } else {
            ",true"
        });
        let rows = async {
            let rows: LibraryRows = if f.filters.is_some() {
                let mut tx = filters::transaction(pool).await?;
                let rows = sql.build_query_as().fetch_one(&mut *tx).await?;
                tx.commit().await?;
                rows
            } else {
                sql.build_query_as().fetch_one(pool).await?
            };
            Ok::<_, ApiError>(rows)
        };
        let options = async {
            Ok(match first {
                true => Some(library_options(pool, user, libs, &group, &f.copies).await?),
                false => None,
            })
        };
        let totals = async {
            Ok(match whole && first {
                true => {
                    whole_totals(pool, libs, &selected, &f.copies, letters.then_some(order)).await?
                }
                false => (None, None),
            })
        };
        let (rows, options, totals) = tokio::try_join!(rows, options, totals)?;
        let (mut ids, mut total, mut letters, counts, anchor_found) = rows;
        if whole {
            (total, letters) = totals;
        }
        if !anchor_found {
            return Err(invalid());
        }
        if ids.len() > limit as usize {
            ids.truncate(limit as usize);
            self.next_offset = f.after.is_none().then_some(f.offset + limit);
            self.next_cursor = (!sequence).then(|| ids.last().copied()).flatten();
        }
        self.put("results", ids);
        self.total = total;
        self.letters = letters.map(|SqlJson(letters)| letters);
        if let Some(SqlJson(counts)) = counts {
            self.saved = Some(saved::layout(self, f, named, counts, sort, libs.is_empty()));
        }
        if let Some((options, genres)) = options {
            self.options = Some(options);
            self.genres = genres;
            self.filters = f.filters.is_some().then_some(combined);
        }
        Ok(())
    }
}

// Search and shuffle accept the same optional genre and artist or album scope.
fn restrict(sql: &mut QueryBuilder<Postgres>, request: &Browse) {
    if let Some(genre) = &request.genre {
        if matches!(request.view, View::Shuffle) && request.group.as_deref() == Some("songs") {
            song_genre_filter(sql, genre);
        } else {
            detail_filter(sql, "genre", genre);
        }
    }
    if let Some(keyword) = &request.keyword {
        keyword_filter(sql, keyword);
    }
    if let Some(id) = request.id {
        parent_filter(sql, request.copies.members(id));
    }
    sound_filters(sql, request);
}

// Compare NULLS LAST in either direction, then defer equal keys to the caller's tie-breaker.
fn seek_after(
    sql: &mut QueryBuilder<Postgres>,
    order: Direction,
    tie: impl FnOnce(&mut QueryBuilder<Postgres>),
) {
    sql.push("(page.sort_key ").push(order.comparison()).push(
        " a.sort_key
        OR (page.sort_key IS NULL AND a.sort_key IS NOT NULL)
        OR (page.sort_key IS NOT DISTINCT FROM a.sort_key AND (",
    );
    tie(sql);
    sql.push(")))");
}

fn fold_sql(sql: &mut QueryBuilder<Postgres>, expression: &str) {
    sql.push("heya_search_fold(").push(expression).push(")");
}

/// A song matches by its own words and those of its album and artist.
fn song_words(sql: &mut QueryBuilder<Postgres>, song: &str, words: Vec<String>) {
    sql.push("(SELECT heya_search_loose(concat_ws(' ',")
        .push(song)
        .push(
            ".search_terms,a.search_terms,r.search_terms))
             FROM entities a LEFT JOIN entities r ON r.id=a.parent_id WHERE a.id=",
        )
        .push(song)
        .push(".parent_id) LIKE ALL(")
        // Punctuation does not count, as in the main search: \"acdc\" finds AC/DC.
        .push_bind(
            words
                .into_iter()
                .map(|word| {
                    let loose =
                        word.replace(['-', '.', '\'', '’', '/', '‐', ':', ',', '!', '?', '*'], "");
                    if loose == "%%" { word } else { loose }
                })
                .collect::<Vec<_>>(),
        )
        .push(")");
}

async fn search_words(pool: &PgPool, query: &str) -> Result<(String, Vec<String>), ApiError> {
    if query.trim().is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let term: String = sqlx::query_scalar("SELECT heya_search_fold($1)")
        .bind(query)
        .fetch_one(pool)
        .await?;
    let mut words = term
        .split_whitespace()
        .map(|w| {
            format!(
                "%{}%",
                w.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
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
            && (f.offset == 0 || f.seed.is_some())
            && f.genre.is_none()
            && f.keyword.is_none()
            && !f.sound_filtered()
            && f.q.trim().is_empty()
            && f.sort.is_none()
        {
            let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
            // Shuffled first, so that only the songs drawn are looked up in the
            // files. Nearly every song has one, so a few to spare are enough.
            let wanted = i64::from(f.offset) + i64::from(limit) + 1;
            let mut spare = Some(wanted * 2 + 100);
            let mut rows: Vec<Uuid> = loop {
                let rows: Vec<(Option<Uuid>, i64)> = sqlx::query_as(
                    "WITH drawn AS MATERIALIZED (
                        SELECT b.id,CASE WHEN $3::bigint IS NULL THEN random() END AS chance,
                            hashtextextended(b.id::text,coalesce($3,0)) AS place
                        FROM entities b WHERE b.available AND b.kind='track' AND b.library_id=ANY($1)
                          AND b.id NOT IN (SELECT unnest($4::uuid[])) AND b.id NOT IN (SELECT unnest($6::uuid[])) AND b.id<>ALL(ARRAY(
                            SELECT m.entity_id FROM lists l JOIN list_items m ON m.list_id=l.id
                            WHERE l.type='disliked' AND l.account_id=$7 AND m.entity_id IS NOT NULL))
                        ORDER BY chance,place,b.id LIMIT $8)
                     SELECT page.id,n FROM (SELECT count(*) AS n FROM drawn) total LEFT JOIN LATERAL (
                        SELECT d.id,d.chance,d.place FROM drawn d
                        WHERE EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
                            WHERE s.entity_id=d.id AND f.status='ok')
                        ORDER BY d.chance,d.place,d.id LIMIT $2 OFFSET $5) page ON true
                     ORDER BY page.chance,page.place,page.id",
                )
                .bind(libs)
                .bind(i64::from(limit + 1))
                .bind(f.seed)
                .bind(f.copies.hidden())
                .bind(i64::from(f.offset))
                .bind(&shunned)
                .bind(user)
                .bind(spare)
                .fetch_all(pool)
                .await?;
                let drawn = rows.first().map_or(0, |(_, drawn)| *drawn);
                let songs: Vec<Uuid> = rows.into_iter().filter_map(|(id, _)| id).collect();
                if songs.len() > limit as usize || spare.is_none_or(|spare| drawn < spare) {
                    break songs;
                }
                spare = None;
            };
            if rows.len() > limit as usize {
                rows.pop();
                // Without a seed the next page would draw new random songs.
                self.next_offset = f.seed.map(|_| f.offset + limit);
            }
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
            if shuffle && f.offset != 0 && f.seed.is_none() {
                return Err(invalid());
            }
            let list_id = if name == "loved" {
                None
            } else {
                Some(crate::http::profile::named_id(name, "playlist").ok_or_else(invalid)?)
            };
            let loved = list_id.is_none();
            let (_, words) = search_words(pool, &f.q).await?;
            let members = |sql: &mut QueryBuilder<Postgres>| {
                sql.push(
                    " FROM lists l JOIN list_items m ON m.list_id=l.id
                     JOIN entities b ON b.id=m.entity_id WHERE l.account_id=",
                );
                sql.push_bind(user)
                    .push(" AND l.type=")
                    .push_bind(if loved { "loved" } else { "playlist" });
                if let Some(id) = list_id {
                    sql.push(" AND l.id=").push_bind(id);
                }
                sql.push(" AND b.available AND b.library_id=ANY(")
                    .push_bind(libs.to_vec())
                    .push(") AND b.kind='track'");
            };
            if f.offset == 0 && !shuffle {
                let mut sql = QueryBuilder::new(
                    "SELECT sum(duration_ms)::bigint FROM (SELECT DISTINCT b.id,b.duration_ms",
                );
                members(&mut sql);
                sql.push(") songs");
                self.duration_ms = sql.build_query_scalar().fetch_one(pool).await?;
            }
            let mut sql = QueryBuilder::new("SELECT b.id");
            members(&mut sql);
            if !words.is_empty() {
                sql.push(" AND ");
                song_words(&mut sql, "b", words);
            }
            sql.push(" GROUP BY b.id ORDER BY ");
            if let Some((sort, key)) = f
                .sort
                .as_deref()
                .filter(|_| loved)
                .and_then(|sort| song_sort(sort).map(|key| (sort, key)))
            {
                let order = f.order.unwrap_or_else(|| song_order(sort));
                sql.push(key)
                    .push(order.sql())
                    .push(" NULLS LAST,b.id")
                    .push(order.sql());
            } else {
                if let (true, Some(seed)) = (shuffle, f.seed) {
                    sql.push("hashtextextended(b.id::text,")
                        .push_bind(seed)
                        .push("),");
                } else if shuffle {
                    sql.push("random(),");
                }
                if loved {
                    sql.push("max(m.id::text) DESC,");
                }
                sql.push("min(m.position),b.id");
            }
            sql.push(" LIMIT ")
                .push_bind(i64::from(limit + 1))
                .push(" OFFSET ")
                .push_bind(i64::from(f.offset));
            let mut rows: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
            if rows.len() > limit as usize {
                rows.pop();
                self.next_offset = (!shuffle || f.seed.is_some()).then_some(f.offset + limit);
            }
            if let Some(list) = list_id
                && crate::services::links::is_linked(pool, user, list).await?
            {
                let mut all = QueryBuilder::new("SELECT DISTINCT b.id");
                members(&mut all);
                let shown: Vec<Uuid> = all.build_query_scalar().fetch_all(pool).await?;
                let missing = crate::services::links::missing_rows(
                    pool,
                    user,
                    list,
                    &shown.into_iter().collect(),
                )
                .await
                .map_err(ApiError::unavailable)?;
                self.missing_count = Some(missing.len());
                // They have a place in the order of the playlist alone.
                if !shuffle && f.q.trim().is_empty() {
                    let first = f.offset == 0;
                    self.missing = missing
                        .into_iter()
                        .filter(|row| row.after_item_id.map_or(first, |song| rows.contains(&song)))
                        .collect();
                }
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
        let mut builder = QueryBuilder::new("SELECT b.id FROM entities b");
        scope(&mut builder, libs, &kinds, &f.copies);
        restrict(&mut builder, f);
        if !f.copies.hidden().is_empty() {
            builder
                .push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(f.copies.hidden())
                .push("))");
        }
        // Shuffling a turned-down artist or album by hand still plays it.
        let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
        if !f.id.is_some_and(|id| shunned.contains(&id)) {
            builder
                .push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(shunned)
                .push("))");
        }
        if let Some(first) = words.first() {
            builder
                .push(" AND b.search_terms LIKE ")
                .push_bind(first)
                .push(" AND b.search_terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        builder.push(
            " AND (b.kind<>'track' OR EXISTS(
            SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
            WHERE s.entity_id=b.id AND f.status='ok'))
            ORDER BY CASE WHEN ",
        );
        builder
            .push_bind(f.seed)
            .push("::bigint IS NULL THEN random() END,hashtextextended(b.id::text,")
            .push_bind(f.seed.unwrap_or_default())
            .push("),b.id");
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
    /// The account has an age limit, so a client keeps no page of it on disk.
    age_limited: bool,
}

/// `grants` changes with what the account may see: its libraries and its age
/// limit. A client drops the pages it has kept when it does.
async fn fingerprint(pool: &PgPool, user: Uuid) -> Result<Revision, ApiError> {
    Ok(sqlx::query_as("SELECT
        md5(concat_ws('|',string_agg(l.id::text,',' ORDER BY l.id),
            (SELECT concat_ws(',',max_age,show_unrated) FROM accounts WHERE id=$1))) AS grants,
        md5(concat_ws('|',string_agg(concat_ws('|',l.id,l.name,l.kind,
            (SELECT b.changed_at FROM entities b WHERE b.library_id=l.id ORDER BY b.changed_at DESC LIMIT 1)),
            ',' ORDER BY l.id),
            (SELECT max(p.shelf_changed_at) FROM entity_progress p WHERE p.account_id=$1),
            (SELECT profile_revision FROM accounts WHERE id=$1),
            (SELECT concat_ws(',',max_age,show_unrated) FROM accounts WHERE id=$1))) AS content,
        coalesce((SELECT max_age IS NOT NULL FROM accounts WHERE id=$1),true) AS age_limited
        FROM library_access a JOIN libraries l ON l.id=a.library_id
        WHERE a.account_id=$1 AND l.removed_at IS NULL")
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
    // A visibility change does not add a play or move a title in history.
    let mut tx = pool.begin().await?;
    sqlx::query(concat!(
        "WITH target AS (
            SELECT b.id,CASE WHEN b.kind='series' THEN b.id ELSE s.parent_id END AS series
            FROM entities b JOIN library_access a USING(library_id)
            JOIN libraries l ON l.id=b.library_id AND l.removed_at IS NULL
            LEFT JOIN entities s ON b.kind='episode' AND s.kind='season' AND s.id=b.parent_id
            WHERE b.available AND b.id=$1 AND a.account_id=$2
              AND b.kind IN ('movie','episode','book','audiobook','series')",
        age_open!("b", "$2"),
        "FOR SHARE OF l
        ), affected AS (
            SELECT id FROM target
            UNION ALL SELECT e.id FROM target t JOIN entities s ON s.parent_id=t.series AND s.kind='season'
              JOIN entities e ON e.parent_id=s.id AND e.kind='episode' AND e.available
        )
        UPDATE entity_progress p SET continue_hidden=$3,
          shelf_changed_at=CASE WHEN p.continue_hidden IS DISTINCT FROM $3
                                THEN clock_timestamp() ELSE p.shelf_changed_at END
        WHERE p.account_id=$2 AND p.entity_id IN (SELECT id FROM affected) RETURNING p.entity_id"
    ))
    .bind(id)
    .bind(session.user)
    .bind(value.hidden)
    .fetch_one(&mut *tx)
    .await?;
    crate::http::events::notify_watch(&mut tx, session.user, id).await?;
    tx.commit().await?;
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
    /// The film or show of the libraries that the person is best known for, of
    /// those that the account may see.
    known: Option<String>,
}

impl Page {
    async fn person(&mut self, pool: &PgPool, libs: &[Uuid], f: &Browse) -> Result<(), ApiError> {
        let id = f
            .person
            .as_deref()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(invalid)?;
        let mut keys: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1){}
             AND EXISTS (SELECT FROM credits c WHERE c.entity_id=b.id AND c.person_id=$2)
             ORDER BY {} DESC NULLS LAST,b.id LIMIT 61 OFFSET $3",
            f.copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .bind(Uuid::parse_str(id).map_err(|_| invalid())?)
        .bind(i64::from(f.offset))
        .fetch_all(pool)
        .await?;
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

fn named(link: &Value) -> crate::rights::Named {
    let id = link["id"].as_str().unwrap_or_default();
    let mut named = crate::rights::Named::default();
    named.record = Uuid::parse_str(id).ok();
    let refs = link["refs"].as_array().into_iter().flatten();
    for reference in refs.filter_map(Value::as_str).chain([id]) {
        named.add(reference);
    }
    named
}

// Shared links refer to catalog entities. Only map a link to a local title
// if this account can read it. Prefer one deterministic local copy.
async fn resolve_related(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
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
        let local: std::collections::HashMap<Uuid, Uuid> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT ON (m.provider_entity_key) m.provider_entity_key,b.id FROM entity_metadata m
             JOIN entities b ON b.id=m.entity_id
             WHERE m.provider_entity_key=ANY($1) AND b.available AND b.library_id=ANY($2) AND b.kind=ANY($3){}
             ORDER BY m.provider_entity_key,b.id",
            copies.age_condition("b")
        )))
        .bind(candidates)
        .bind(libs)
        .bind(if field == "similar" {
            vec!["artist"]
        } else {
            vec!["movie", "series"]
        })
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for link in links.iter_mut() {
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
        // A link also carries the name of its title, so one that the age
        // limit closes is left out whole.
        if field == "related" {
            let titles: Vec<_> = links.iter().map(named).collect();
            let mut back = copies.age().keeps_back(pool, &titles).await?.into_iter();
            links.retain_mut(|link| {
                let back = back.next() == Some(true);
                // The other IDs are for this check alone.
                if let Some(link) = link.as_object_mut() {
                    link.remove("refs");
                }
                link.get("owned").is_some() || !back
            });
        }
    }
    Ok(ids)
}
