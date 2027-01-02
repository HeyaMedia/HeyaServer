use super::*;

#[derive(Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum View {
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
pub enum Direction {
    Asc,
    Desc,
}

impl Direction {
    pub fn comparison(self) -> &'static str {
        match self {
            Self::Asc => ">",
            Self::Desc => "<",
        }
    }

    pub fn sql(self) -> &'static str {
        match self {
            Self::Asc => " ASC",
            Self::Desc => " DESC",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, JsonSchema, Default)]
#[serde(default)]
pub struct Browse {
    #[serde(skip)]
    pub copies: copies::Copies,
    /// The age limit of the viewer. It comes from the sign-in, never from the
    /// request.
    #[serde(skip)]
    pub age: crate::rights::Age,
    pub view: View,
    /// movies, tv, series, anime, video (movies, series and anime), music, albums, songs, books or audiobooks.
    /// Search also accepts episodes, collections, people, playlists and music_all.
    /// Omit the group for an overview across the library.
    pub group: Option<String>,
    pub library_id: Option<Uuid>,
    /// Detail item or optional artist/album for a queue.
    pub id: Option<Uuid>,
    pub q: String,
    /// A playlist or list. For the smart view, a smart playlist, a smart list or
    /// an automatic list: recently_added, recently_played or fresh.
    pub list: Option<String>,
    /// Smart view only: the rules as JSON, in the shape the page returns in `smart`.
    pub rules: Option<String>,
    pub person: Option<String>,
    pub genre: Option<String>,
    /// A movie or series keyword, compared without case.
    pub keyword: Option<String>,
    pub year: Option<i32>,
    pub decade: Option<i32>,
    pub content_rating: Option<String>,
    pub collection: Option<String>,
    pub country: Option<String>,
    pub studio: Option<String>,
    pub role: Option<CreditRole>,
    /// Library and shuffle views of songs: relaxed, happy, sad, aggressive,
    /// party, acoustic, electronic or instrumental.
    pub mood: Option<String>,
    /// The slowest tempo, for the same song views.
    pub bpm_from: Option<i32>,
    /// The fastest tempo, for the same song views.
    pub bpm_to: Option<i32>,
    pub filter: Option<String>,
    /// Library and saved views: combined filters as a JSON object, in the shape
    /// the first page returns in `filters`.
    pub filters: Option<String>,
    pub field: Option<FacetField>,
    #[serde(rename = "type")]
    pub row_type: Option<String>,
    /// Song lists support title, artist, album, year, duration and added.
    /// view=facets takes name (the default) or count, the largest first.
    /// The collections section takes count (the default), title, added or year.
    pub sort: Option<String>,
    pub order: Option<Direction>,
    pub seed: Option<i64>,
    /// Roulette only: the lowest primary rating, 0 to 100.
    pub min_rating: Option<u8>,
    /// Roulette only: the longest movie, in minutes. Series are never left out by length.
    pub max_minutes: Option<u32>,
    /// A Home or dashboard section ID: one page of that section from `offset`.
    pub section: Option<String>,
    /// Home only: load one part by itself. `outline` lists the rows without
    /// their titles, `banner` and `shell` hold what is around the rows, and a
    /// row's ID gives its first titles. An empty row has no section in the answer.
    ///
    /// Library view: `totals` gives `total`, `letters` and `options` without
    /// any title, after a first page with `totals_pending`.
    pub part: Option<String>,
    /// Library view: the first page may come without its count. It then says
    /// `totals_pending`.
    pub later: bool,
    pub limit: Option<u32>,
    pub offset: u32,
    /// Continue a catalog page after the last result from the prior page.
    pub after: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub enum BrowseResponse {
    Library(Box<Page>),
    Facets(FacetPage),
}

#[derive(Deserialize, JsonSchema)]
pub struct Resolve {
    pub ids: Vec<Uuid>,
}

/// Songs in a fixed order, as `POST /v1/browse/resolve` gives them.
pub struct Listed {
    /// The songs with their albums and artists.
    pub items: Vec<Item>,
    /// `results` has the songs in order.
    pub shelves: BTreeMap<String, Vec<Uuid>>,
    pub total: usize,
    pub duration_ms: i64,
}

pub async fn listed_songs(pool: &PgPool, user: Uuid, ids: Vec<Uuid>) -> Result<Listed, ApiError> {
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

pub async fn resolve(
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

pub fn kinds(group: Option<&str>) -> Result<Vec<&'static str>, ApiError> {
    Ok(match group.unwrap_or("all") {
        "movies" => vec!["movie"],
        "music_videos" => vec!["music_video"],
        "video" => vec!["movie", "tv", "anime", "music_video"],
        "tv" => vec!["tv", "anime"],
        "series" => vec!["tv"],
        "anime" => vec!["anime"],
        "music" => vec!["artist"],
        "albums" => vec!["album"],
        "songs" => vec!["track"],
        "books" => vec!["book"],
        "audiobooks" => vec!["audiobook"],
        "all" => vec!["movie", "tv", "anime", "artist", "book", "music_video"],
        _ => return Err(invalid()),
    })
}

impl Browse {
    pub fn sound_filtered(&self) -> bool {
        self.mood.is_some() || self.bpm_from.is_some() || self.bpm_to.is_some()
    }

    pub fn sound_valid(&self) -> bool {
        sound_values(self.mood.as_deref(), self.bpm_from, self.bpm_to)
    }
}

pub(super) fn sound_values(mood: Option<&str>, from: Option<i32>, to: Option<i32>) -> bool {
    mood.is_none_or(sound::is_mood)
        && [from, to]
            .into_iter()
            .flatten()
            .all(|bpm| (0..=1000).contains(&bpm))
        && from.zip(to).is_none_or(|(from, to)| from <= to)
}

/// The account's libraries in the order of `libraries`, without their counts.
pub async fn named_libraries(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Library>> {
    sqlx::query_as(
        "SELECT l.id,l.name,l.kind,0::bigint AS roots FROM library_access g
         JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL ORDER BY l.name",
    )
    .bind(user)
    .fetch_all(pool)
    .await
}

pub async fn check_grants(pool: &PgPool, user: Uuid, libs: &[Uuid]) -> Result<(), ApiError> {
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

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "BrowseRevision")]
pub struct Revision {
    pub grants: String,
    pub content: String,
    /// The account has an age limit, so a client keeps no page of it on disk.
    pub age_limited: bool,
}

/// `grants` changes with what the account may see: its libraries and its age
/// limit. A client drops the pages it has kept when it does.
pub async fn fingerprint(pool: &PgPool, user: Uuid) -> Result<Revision, ApiError> {
    Ok(sqlx::query_as("SELECT
        md5(concat_ws('|',string_agg(l.id::text,',' ORDER BY l.id),
            (SELECT concat_ws(',',max_age,show_unrated) FROM accounts WHERE id=$1))) AS grants,
        md5(concat_ws('|',string_agg(concat_ws('|',l.id,l.name,l.kind,
            (SELECT b.changed_at FROM entities b WHERE b.library_id=l.id ORDER BY b.changed_at DESC LIMIT 1)),
            ',' ORDER BY l.id),
            (SELECT max(p.shelf_changed_at) FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=$1),
            (SELECT profile_revision FROM accounts WHERE id=$1),
            (SELECT concat_ws(',',max_age,show_unrated) FROM accounts WHERE id=$1))) AS content,
        coalesce((SELECT max_age IS NOT NULL FROM accounts WHERE id=$1),true) AS age_limited
        FROM library_access a JOIN libraries l ON l.id=a.library_id
        WHERE a.account_id=$1 AND l.removed_at IS NULL")
        .bind(user).fetch_one(pool).await?)
}
pub async fn revision(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<Revision>, ApiError> {
    Ok(Json(fingerprint(&pool, session.user).await?))
}

pub fn named(link: &Value) -> crate::rights::Named {
    let id = link["id"].as_str().unwrap_or_default();
    let mut named = crate::rights::Named::default();
    named.record = Uuid::parse_str(id).ok();
    let refs = link["refs"].as_array().into_iter().flatten();
    for reference in refs.filter_map(Value::as_str).chain([id]) {
        named.add(reference);
    }
    named
}
