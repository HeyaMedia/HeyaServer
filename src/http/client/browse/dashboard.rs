//! Dedicated section dashboards. Bound each shelf independently of Home and
//! keep the complete library navigation available even when a shelf is absent.
use super::*;
use crate::http::say::{Heading, Say};
use home::HomeLayout;

#[derive(Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DashboardGroup {
    Movies,
    Tv,
    Books,
}

impl DashboardGroup {
    fn read(f: &Browse) -> Result<Self, ApiError> {
        match f.group.as_deref() {
            Some("movies") => Ok(Self::Movies),
            Some("tv") => Ok(Self::Tv),
            Some("books") => Ok(Self::Books),
            _ => Err(invalid()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::Tv => "tv",
            Self::Books => "books",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Movies => "Movies",
            Self::Tv => "TV",
            Self::Books => "Books",
        }
    }
    fn libraries(self) -> &'static [&'static str] {
        match self {
            Self::Movies => &["movies"],
            Self::Tv => &["tv", "anime"],
            Self::Books => &["books", "audiobooks"],
        }
    }
    fn roots(self) -> &'static [&'static str] {
        match self {
            Self::Movies => &["movie"],
            Self::Tv => &["series"],
            Self::Books => &["book"],
        }
    }
    /// The Continue rows: section ID, title, progress kind and count key.
    fn continuing(self) -> &'static [(&'static str, &'static str, &'static str, &'static str)] {
        match self {
            Self::Movies => &[("watching", "Continue watching", "movie", "movie")],
            Self::Tv => &[("watching", "Continue watching", "episode", "tv")],
            Self::Books => &[
                ("reading", "Continue reading", "book", "book"),
                ("listening", "Continue listening", "audiobook", "audiobook"),
            ],
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Dashboard {
    group: DashboardGroup,
    title: String,
    library_id: Option<Uuid>,
    hero: Vec<Uuid>,
    empty: Option<DashboardEmpty>,
    summary: DashboardSummary,
    roulette: Option<Roulette>,
    sections: Vec<DashboardSection>,
    collections: Vec<DashboardCollection>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DashboardEmpty {
    NoGrants,
    NoTitles,
}

#[derive(Default, Serialize, JsonSchema)]
struct DashboardSummary {
    titles: i64,
    in_progress: i64,
    saved: i64,
    episodes: i64,
    audiobooks: i64,
}

#[derive(Serialize, JsonSchema)]
struct Roulette {
    #[schemars(extend("const" = "shuffle"))]
    view: &'static str,
    filter: &'static str,
    group: DashboardGroup,
    library_id: Option<Uuid>,
    limit: u8,
}

#[derive(Serialize, JsonSchema)]
struct Destination {
    #[schemars(extend("enum" = ["library", "saved"]))]
    view: &'static str,
    group: &'static str,
    sort: &'static str,
    library_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    collection: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct DashboardSection {
    id: String,
    title: String,
    /// The title for other languages. Null when it has no value inside.
    title_say: Option<Say>,
    layout: HomeLayout,
    shelf: String,
    total: i64,
    more: Option<Destination>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct DashboardCollection {
    id: String,
    name: String,
    count: i64,
    cover_item_id: Uuid,
    more: Destination,
}

/// A collection's ID, name, size and first title.
type CollectionRow = (String, String, i64, Uuid);

impl DashboardCollection {
    fn new(
        group: DashboardGroup,
        library_id: Option<Uuid>,
        (id, name, count, cover_item_id): CollectionRow,
    ) -> Self {
        Self {
            more: Destination {
                view: "library",
                group: group.name(),
                sort: "title",
                library_id,
                collection: Some(id.clone()),
            },
            id,
            name,
            count,
            cover_item_id,
        }
    }
}

// Each shelf's first page and its later section pages share one query, so
// their order matches. Every order ends on the item ID.

/// Saved titles, the newest addition first, and how many are saved. Saved
/// seasons and episodes count with series.
async fn saved_shelf(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    let mut kinds = roots.to_vec();
    if roots.contains(&"series") {
        kinds.extend(["season", "episode"]);
    }
    sqlx::query_as(concat!(
        "WITH kept AS NOT MATERIALIZED (
            SELECT b.id,b.added_at FROM entities b
            WHERE b.available AND b.library_id=ANY($1) AND b.kind=ANY($2) AND EXISTS(
                SELECT FROM lists l JOIN list_items m ON m.list_id=l.id
                WHERE l.account_id=$3 AND l.type='saved' AND m.entity_id=b.id)",
            crate::rights::age_open!("b", "$3"),
            "
         ) SELECT count(*),ARRAY(SELECT id FROM kept ORDER BY added_at DESC,id DESC LIMIT $4 OFFSET $5)
         FROM kept"
    ))
    .bind(libs)
    .bind(kinds)
    .bind(user)
    .bind(limit)
    .bind(offset)
    .fetch_one(pool)
    .await
}

/// The newest roots, for Recently added and Audiobooks. A show is as new as
/// its newest episode.
async fn recent_shelf(
    pool: &PgPool,
    libs: &[Uuid],
    roots: &[&str],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    if roots == ["series"] {
        return home::recent_shows(pool, libs, hidden, offset, limit).await;
    }
    sqlx::query_scalar(
        "SELECT id FROM entities WHERE available AND library_id=ANY($1) AND kind=ANY($2)
         AND id NOT IN (SELECT unnest($5::uuid[]))
         ORDER BY added_at DESC,id DESC LIMIT $3 OFFSET $4",
    )
    .bind(libs)
    .bind(roots)
    .bind(limit)
    .bind(offset)
    .bind(hidden)
    .fetch_all(pool)
    .await
}

/// Each library's newest titles, one shelf per library in the given order.
async fn library_shelves(
    pool: &PgPool,
    ids: &[Uuid],
    offset: i64,
    limit: i64,
    copies: &copies::Copies,
) -> sqlx::Result<Vec<Vec<Uuid>>> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT ARRAY(SELECT b.id FROM entities b WHERE b.available AND b.library_id=l.id{}
         AND b.kind IN ('movie','series','book','audiobook')
         ORDER BY b.added_at DESC,b.id DESC LIMIT $2 OFFSET $3)
         FROM unnest($1::uuid[]) WITH ORDINALITY l(id,n) ORDER BY n",
        copies.age_condition("b")
    )))
    .bind(ids)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// The order of the collections: the largest first, by title, the one with the
/// newest title first, or by the year of their first title.
fn collection_order(sort: Option<&str>, order: Option<Direction>) -> Result<String, ApiError> {
    let (column, usual) = match sort.unwrap_or("count") {
        // The third column of the shelf: the number that the card shows.
        "count" => ("3", Direction::Desc),
        "title" => ("lower(l.name)", Direction::Asc),
        "added" => ("max(b.added_at)", Direction::Desc),
        "year" => ("min(b.year)", Direction::Asc),
        _ => return Err(invalid()),
    };
    let way = order.unwrap_or(usual).sql();
    Ok(format!("{column}{way} NULLS LAST,lower(l.name),l.id"))
}

/// The collections in this order, and how many there are.
async fn collection_shelf(
    pool: &PgPool,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
    order: &str,
    copies: &copies::Copies,
) -> sqlx::Result<(i64, Vec<CollectionRow>)> {
    let age = copies.age_condition("b");
    // The length of a viewing order counts titles that the limit may close.
    let ordered = !copies.age_limited();
    let rows=sqlx::query_as::<_,(String,String,i64,Uuid,i64)>(sqlx::AssertSqlSafe(format!(
        "{}{ordered}{}{age} GROUP BY l.id ORDER BY {order} LIMIT $3 OFFSET $4",
        "SELECT coalesce(l.collection_key,l.id::text),l.name,coalesce((SELECT nullif(count(*),0) FROM list_orders o JOIN list_order_items i ON i.order_id=o.id
             WHERE o.list_id=l.id AND o.position=0 AND ",
        concat!("),count(DISTINCT b.id)),
         (array_agg(b.id ORDER BY ", "b.year", " NULLS LAST,b.id))[1],count(*) OVER ()
         FROM lists l JOIN list_items m ON m.list_id=l.id JOIN entities b ON b.id=m.entity_id
         WHERE l.type='collection' AND l.name IS NOT NULL AND b.available AND b.library_id=ANY($1) AND b.kind=ANY($2)", not_covered!())
    )))
    .bind(libs).bind(roots).bind(limit).bind(offset).fetch_all(pool).await?;
    let total = rows.first().map_or(0, |r| r.4);
    Ok((
        total,
        rows.into_iter()
            .map(|(id, name, count, cover, _)| (id, name, count, cover))
            .collect(),
    ))
}

pub(super) async fn libraries(
    pool: &PgPool,
    user: Uuid,
    f: &Browse,
    age: crate::rights::Age,
) -> Result<Vec<Library>, ApiError> {
    let group = DashboardGroup::read(f)?;
    counted_libraries(pool, user, age, Some(group.libraries())).await
}

/// The most titles one spin returns: enough to fill the client's reel.
const ROULETTE_REEL: u32 = 30;

/// Random unstarted titles, one by default or up to a reel's worth. A genre, a
/// decade, a lowest rating and a longest movie runtime narrow the draw. Filter
/// `unwatched_everyone` leaves out titles any account has started.
pub(super) async fn roulette(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    f: &Browse,
) -> Result<Vec<Uuid>, ApiError> {
    let group = DashboardGroup::read(f)?;
    let limit = f.limit.unwrap_or(1);
    if f.offset != 0
        || !(1..=ROULETTE_REEL).contains(&limit)
        || f.min_rating.is_some_and(|rating| rating > 100)
        || f.genre
            .as_deref()
            .is_some_and(|g| g.is_empty() || g.len() > 256)
        || f.keyword
            .as_deref()
            .is_some_and(|k| k.is_empty() || k.len() > 256)
    {
        return Err(invalid());
    }
    Ok(sqlx::query_scalar(concat!(
        include_str!("unstarted.sql"),
        " SELECT c.id FROM candidates c JOIN entities b ON b.id=c.id
          WHERE ($4::text IS NULL OR EXISTS(SELECT FROM entities_details d
                  WHERE d.entity_id=b.id AND d.key='genre' AND octet_length(d.value)<=2500
                    AND d.value=$4))
            AND ($9::text IS NULL OR EXISTS(SELECT FROM entities_details d
                  WHERE d.entity_id=b.id AND d.key='keyword' AND lower(d.value)=lower($9)))
            AND ($5::integer IS NULL OR (",
        "b.year",
        "/10*10)=$5)
            AND ($6::real IS NULL OR b.rating>=$6)
            AND ($7::bigint IS NULL OR b.kind<>'movie' OR b.duration_ms<=$7)
          ORDER BY random() LIMIT $8"
    ))
    .bind((f.filter.as_deref() != Some("unwatched_everyone")).then_some(user))
    .bind(libs)
    .bind(group.roots())
    .bind(f.genre.as_deref())
    .bind(f.decade)
    .bind(f.min_rating.map(f32::from))
    .bind(f.max_minutes.map(|minutes| i64::from(minutes) * 60_000))
    .bind(i64::from(limit))
    .bind(f.keyword.as_deref())
    .fetch_all(pool)
    .await?)
}

// Rank unseen titles by overlap with genres in recent activity. With no
// overlap, use rated titles and label the shelf accordingly.
#[derive(sqlx::FromRow)]
pub(super) struct Picks {
    pub(super) personalized: bool,
    eligible: i64,
    pub(super) total: i64,
    pub(super) items: Vec<Uuid>,
}
pub(super) async fn picks(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Picks> {
    sqlx::query_as(concat!(include_str!("unstarted.sql"),
        ", recent AS (
            SELECT b.id FROM activity a JOIN entities b USING(id)
            WHERE b.available AND b.library_id=ANY($2) AND b.kind=ANY($3)
            ORDER BY a.touched DESC NULLS LAST,b.id LIMIT 40
         ), interests AS (
            SELECT d.value FROM recent r JOIN entities_details d ON d.entity_id=r.id AND d.key='genre'
            GROUP BY d.value ORDER BY count(*) DESC,d.value LIMIT 5
         ), matched AS MATERIALIZED (
            -- One probe of the lookup index per interest. A test per candidate
            -- is estimated so high that PostgreSQL compiles it, which costs more
            -- than the query.
            SELECT DISTINCT entity_id FROM entities_details
            WHERE key='genre' AND octet_length(value)<=2500
              AND value=ANY(ARRAY(SELECT value FROM interests))
         ), ranked AS (
            SELECT id,rating,added_at,id IN (SELECT entity_id FROM matched) AS genre_match
            FROM candidates
         ), stats AS (
            SELECT count(*) AS eligible, count(*) FILTER(WHERE genre_match) matches,count(rating) rated, coalesce(bool_or(genre_match),false) AS personalized FROM ranked
         )
         SELECT personalized,eligible,CASE WHEN personalized THEN matches ELSE rated END AS total,ARRAY(
            SELECT id FROM ranked WHERE CASE WHEN personalized THEN genre_match ELSE rating IS NOT NULL END
            ORDER BY rating DESC NULLS LAST,added_at DESC,id LIMIT $4 OFFSET $5
         ) AS items FROM stats"))
        .bind(user).bind(libs).bind(roots).bind(limit).bind(offset).fetch_one(pool).await
}

impl Dashboard {
    fn add(&mut self, page: &mut Page, section: DashboardSection, ids: Vec<Uuid>) {
        if ids.is_empty() {
            return;
        }
        page.put(&section.shelf, ids);
        self.sections.push(section);
    }

    async fn recommendation_rows(
        &mut self,
        page: &mut Page,
        pool: &PgPool,
        f: &Browse,
        recommend: recommend::Recommend<'_>,
        top: bool,
    ) -> Result<(), ApiError> {
        let above: Vec<Uuid> = page.shelves.values().flatten().copied().collect();
        // Continue holds episodes; their series count as shown.
        let series: Vec<Uuid> = sqlx::query_scalar(
            "SELECT s.parent_id FROM entities e JOIN entities s ON s.id=e.parent_id
             WHERE e.id=ANY($1) AND e.kind='episode'",
        )
        .bind(&above)
        .fetch_all(pool)
        .await?;
        let shown = above
            .into_iter()
            .chain(series)
            .map(|id| f.copies.primary(id))
            .collect();
        for row in recommend.rows(shown, top).await? {
            self.add(
                page,
                DashboardSection::new(&row.id, &row.title.title, HomeLayout::Posters, row.total)
                    .say(row.title.say),
                row.items,
            );
        }
        Ok(())
    }

    fn collection_rows(&mut self, page: &mut Page, total: i64, rows: Vec<CollectionRow>) {
        for row in rows {
            self.collections
                .push(DashboardCollection::new(self.group, self.library_id, row));
        }
        self.add(
            page,
            DashboardSection::new("collections", "Collections", HomeLayout::Collections, total),
            self.collections.iter().map(|c| c.cover_item_id).collect(),
        );
    }
}

impl DashboardSection {
    fn new(id: &str, title: &str, layout: HomeLayout, total: i64) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            title_say: None,
            layout,
            total,
            shelf: id.into(),
            more: None,
        }
    }

    fn say(mut self, say: Option<Say>) -> Self {
        self.title_say = say;
        self
    }

    fn more(mut self, view: &'static str, group: &'static str, library_id: Option<Uuid>) -> Self {
        self.more = Some(Destination {
            view,
            group,
            sort: "added",
            library_id,
            collection: None,
        });
        self
    }
}

impl Page {
    pub(super) async fn dashboard(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let group = DashboardGroup::read(f)?;
        let mut dashboard = Dashboard {
            group,
            library_id: f.library_id,
            title: self
                .libraries
                .iter()
                .find(|l| Some(l.id) == f.library_id)
                .map(|l| l.name.clone())
                .unwrap_or_else(|| group.title().into()),
            hero: Vec::new(),
            empty: None,
            summary: DashboardSummary::default(),
            roulette: None,
            sections: Vec::new(),
            collections: Vec::new(),
        };
        self.totals
            .extend(catalog_totals(pool, libs, &f.copies).await?);
        let title_kinds: &[&str] = if group == DashboardGroup::Tv {
            &["tv", "anime"]
        } else {
            group.roots()
        };
        dashboard.summary.titles = title_kinds.iter().filter_map(|k| self.totals.get(*k)).sum();
        dashboard.summary.episodes = self.totals.get("episode").copied().unwrap_or_default();
        dashboard.summary.audiobooks = self.totals.get("audiobook").copied().unwrap_or_default();
        if dashboard.summary.titles + dashboard.summary.audiobooks == 0 {
            dashboard.empty = Some(if libs.is_empty() {
                DashboardEmpty::NoGrants
            } else {
                DashboardEmpty::NoTitles
            });
            self.dashboard = Some(dashboard);
            return Ok(());
        }
        // Do not repeat the combined shelf when there is only one source.
        let mut rows = Vec::new();
        if f.library_id.is_none() {
            for audio in [false, true] {
                let sources: Vec<_> = self
                    .libraries
                    .iter()
                    .filter(|l| l.roots > 0 && (l.kind == "audiobooks") == audio)
                    .collect();
                if sources.len() < 2 {
                    continue;
                }
                for lib in sources.into_iter().take(24) {
                    let name = if audio { "audiobooks" } else { group.name() };
                    let mut row = DashboardSection::new(
                        &format!("library-{}", lib.id),
                        &lib.name,
                        if audio {
                            HomeLayout::Squares
                        } else {
                            HomeLayout::Posters
                        },
                        lib.roots,
                    )
                    .say(Heading::name(&lib.name).say)
                    .more("library", name, Some(lib.id));
                    row.shelf = lib.id.to_string();
                    rows.push((lib.id, row));
                }
            }
        }
        // The parts that do not depend on each other are read together, and
        // added to the page in their order.
        let audiobooks = dashboard.summary.audiobooks > 0;
        let order = collection_order(None, None)?;
        let continuing = async {
            let mut totals = BTreeMap::new();
            let mut rows = Vec::new();
            for &(id, title, kind, key) in group.continuing() {
                let ids =
                    progress::continuing(pool, user, libs, &mut totals, &[kind], 0, 24).await?;
                rows.push((id, title, key, ids));
            }
            Ok::<_, ApiError>((totals, rows))
        };
        let recommendations =
            async { Ok::<_, ApiError>(picks(pool, user, libs, group.roots(), 0, 12).await?) };
        let shelves = async {
            let mut rows = Vec::new();
            for audio in [false, true] {
                if audio && !audiobooks {
                    continue;
                }
                let roots = if audio {
                    &["audiobook"][..]
                } else {
                    group.roots()
                };
                let saved = saved_shelf(pool, user, libs, roots, 0, 16).await?;
                let recent = recent_shelf(pool, libs, roots, f.copies.hidden(), 0, 16).await?;
                rows.push((audio, saved, recent));
            }
            Ok::<_, ApiError>(rows)
        };
        let collections = async {
            Ok::<_, ApiError>(
                collection_shelf(pool, libs, group.roots(), 0, 16, &order, &f.copies).await?,
            )
        };
        let recommend = async {
            Ok::<_, ApiError>(match group {
                DashboardGroup::Books => None,
                _ => {
                    let movies = group == DashboardGroup::Movies;
                    Some(recommend::Recommend::load(pool, user, libs, &f.copies, movies).await?)
                }
            })
        };
        let sources = async {
            let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
            Ok::<_, ApiError>(if ids.is_empty() {
                Vec::new()
            } else if group == DashboardGroup::Tv {
                home::recent_shows_by_library(pool, &ids, f.copies.hidden(), 0, 12).await?
            } else {
                library_shelves(pool, &ids, 0, 12, &f.copies).await?
            })
        };
        let (
            (totals, continuing),
            recommendations,
            shelves,
            (collection_total, collections),
            recommend,
            sources,
        ) = tokio::try_join!(
            continuing,
            recommendations,
            shelves,
            collections,
            recommend,
            sources
        )?;
        self.totals.extend(totals);
        for (id, title, key, ids) in continuing {
            let total = self
                .totals
                .get(&format!("in_progress_{key}"))
                .copied()
                .unwrap_or_default();
            dashboard.summary.in_progress += total;
            dashboard.add(
                self,
                DashboardSection::new(id, title, HomeLayout::Continue, total),
                ids,
            );
        }
        if recommendations.eligible > 0 {
            dashboard.roulette = Some(Roulette {
                view: "shuffle",
                filter: "unwatched",
                group,
                library_id: f.library_id,
                limit: 1,
            });
        }
        let (id, title) = if recommendations.personalized {
            ("suggested", "Suggested for you")
        } else {
            ("top-rated", "Top rated")
        };
        dashboard.add(
            self,
            DashboardSection::new(id, title, HomeLayout::Posters, recommendations.total),
            recommendations.items,
        );
        for (audio, (count, kept), items) in shelves {
            let (name, layout, total, id, title, saved) = if audio {
                (
                    "audiobooks",
                    HomeLayout::Squares,
                    dashboard.summary.audiobooks,
                    "audiobooks",
                    "Audiobooks",
                    "saved-audiobooks",
                )
            } else {
                (
                    group.name(),
                    HomeLayout::Posters,
                    dashboard.summary.titles,
                    "recent",
                    "Recently added",
                    "saved",
                )
            };
            dashboard.summary.saved += count;
            dashboard.add(
                self,
                DashboardSection::new(
                    saved,
                    if audio { "Saved audiobooks" } else { "Saved" },
                    layout,
                    count,
                )
                .more("saved", name, f.library_id),
                kept,
            );
            dashboard.add(
                self,
                DashboardSection::new(id, title, layout, total).more("library", name, f.library_id),
                items,
            );
        }
        if let Some(recommend) = recommend {
            // Without a genre match, the Top rated row already holds the
            // highest rated unstarted titles.
            dashboard
                .recommendation_rows(self, pool, f, recommend, recommendations.personalized)
                .await?;
        }
        dashboard.collection_rows(self, collection_total, collections);
        for ((_, row), items) in rows.into_iter().zip(sources) {
            dashboard.add(self, row, items);
        }
        self.dashboard = Some(dashboard);
        Ok(())
    }

    /// One page of a dashboard section, in the order of the row on the dashboard.
    pub(super) async fn dashboard_section(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let group = DashboardGroup::read(f)?;
        let id = f.section.as_deref().unwrap_or_default();
        let (limit, offset, take) = section_window(f);
        let roots = if matches!(id, "audiobooks" | "saved-audiobooks") {
            &["audiobook"][..]
        } else {
            group.roots()
        };
        let shelf = group.continuing().iter().find(|row| row.0 == id);
        let (total, ids) = if let Some(&(_, _, kind, key)) = shelf {
            let ids =
                progress::continuing(pool, user, libs, &mut self.totals, &[kind], offset, take)
                    .await?;
            let total = self.totals.get(&format!("in_progress_{key}"));
            (total.copied().unwrap_or_default(), ids)
        } else {
            match id {
                "suggested" | "top-rated" => {
                    let picks = picks(pool, user, libs, group.roots(), offset, take).await?;
                    (picks.total, picks.items)
                }
                "saved" | "saved-audiobooks" => {
                    saved_shelf(pool, user, libs, roots, offset, take).await?
                }
                "recent" | "audiobooks" => (
                    sqlx::query_scalar(
                        "SELECT count(*) FROM entities WHERE available AND library_id=ANY($1) AND kind=ANY($2)
                         AND id NOT IN (SELECT unnest($3::uuid[]))",
                    )
                    .bind(libs)
                    .bind(roots)
                    .bind(f.copies.hidden())
                    .fetch_one(pool)
                    .await?,
                    recent_shelf(pool, libs, roots, f.copies.hidden(), offset, take).await?,
                ),
                "collections" => {
                    let order = collection_order(f.sort.as_deref(), f.order)?;
                    let (total, rows) =
                        collection_shelf(pool, libs, roots, offset, take, &order, &f.copies)
                            .await?;
                    let collections: Vec<_> = rows
                        .into_iter()
                        .map(|row| DashboardCollection::new(group, f.library_id, row))
                        .collect();
                    let ids = collections.iter().map(|c| c.cover_item_id).collect();
                    self.collections = Some(collections);
                    (total, ids)
                }
                _ if group != DashboardGroup::Books && !id.starts_with("library-") => {
                    let movies = group == DashboardGroup::Movies;
                    let recommend =
                        recommend::Recommend::load(pool, user, libs, &f.copies, movies).await?;
                    let ranked = recommend.section(id).await?;
                    let total = ranked.len() as i64;
                    let page = ranked
                        .into_iter()
                        .skip(offset as usize)
                        .take(take as usize)
                        .collect();
                    (total, page)
                }
                _ => {
                    // A library row names a library of the group inside the request's scope.
                    let library = id
                        .strip_prefix("library-")
                        .and_then(|key| Uuid::parse_str(key).ok())
                        .and_then(|key| self.libraries.iter().find(|l| l.id == key))
                        .filter(|l| libs.contains(&l.id))
                        .ok_or_else(invalid)?;
                    let (total, key) = (library.roots, library.id);
                    let mut rows = if group == DashboardGroup::Tv {
                        home::recent_shows_by_library(pool, &[key], f.copies.hidden(), offset, take)
                            .await?
                    } else {
                        library_shelves(pool, &[key], offset, take, &f.copies).await?
                    };
                    (total, rows.pop().unwrap_or_default())
                }
            }
        };
        self.section_page(f, limit, total, ids);
        if let Some(collections) = &mut self.collections {
            collections.truncate(limit as usize);
        }
        Ok(())
    }

    pub(super) fn finish_dashboard(&mut self) {
        if let Some(collections) = &mut self.collections {
            let shown = self.shelves.get("results");
            collections.retain(|c| shown.is_some_and(|ids| ids.contains(&c.cover_item_id)));
        }
        let Some(dashboard) = &mut self.dashboard else {
            return;
        };
        let records: std::collections::HashMap<_, _> =
            self.items.iter().map(|i| (i.id, i)).collect();
        dashboard
            .collections
            .retain(|c| records.contains_key(&c.cover_item_id));
        dashboard.sections.retain(|s| {
            self.shelves
                .get(&s.shelf)
                .is_some_and(|ids| !ids.is_empty())
        });
        for section in &dashboard.sections {
            if matches!(section.layout, HomeLayout::Collections) {
                continue;
            }
            for id in &self.shelves[&section.shelf] {
                let Some(item) = records.get(id) else {
                    continue;
                };
                let root = if item.kind == "episode" {
                    item.parent_id
                        .and_then(|season| records.get(&season)?.parent_id)
                        .and_then(|id| records.get(&id))
                } else {
                    Some(item)
                };
                if let Some(root) = root
                    && root.playable == Some(true)
                    && !dashboard.hero.contains(&root.id)
                    && (root.display.backdrop.is_some()
                        || (dashboard.group == DashboardGroup::Books && root.display.has_cover()))
                {
                    dashboard.hero.push(root.id);
                    if dashboard.hero.len() == 5 {
                        return;
                    }
                }
            }
        }
    }
}
