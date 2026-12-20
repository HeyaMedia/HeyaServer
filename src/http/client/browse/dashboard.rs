//! Dedicated section dashboards. Bound each shelf independently of Home and
//! keep the complete library navigation available even when a shelf is absent.
use super::*;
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
            Self::Tv => &["tv", "anime"],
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
    view: &'static str,
    filter: &'static str,
    group: DashboardGroup,
    library_id: Option<Uuid>,
    limit: u8,
}

#[derive(Serialize, JsonSchema)]
struct Destination {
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

/// Saved roots, the newest addition first, and how many are saved.
async fn saved_shelf(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    let rows = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT b.id,count(*) OVER () FROM browse_item b
         WHERE b.library_id=ANY($1) AND b.kind=ANY($2) AND EXISTS(
             SELECT FROM profile_entry u WHERE u.account_id=$3 AND u.section='saved' AND u.item_id=b.id)
         ORDER BY b.added_at DESC,b.id DESC LIMIT $4 OFFSET $5",
    )
    .bind(libs)
    .bind(roots)
    .bind(user)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok((
        rows.first().map_or(0, |r| r.1),
        rows.into_iter().map(|r| r.0).collect(),
    ))
}

/// The newest roots, for Recently added and Audiobooks.
async fn recent_shelf(
    pool: &PgPool,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM browse_item WHERE library_id=ANY($1) AND kind=ANY($2)
         ORDER BY added_at DESC,id DESC LIMIT $3 OFFSET $4",
    )
    .bind(libs)
    .bind(roots)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Each library's newest titles, one shelf per library in the given order.
async fn library_shelves(
    pool: &PgPool,
    ids: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Vec<Uuid>>> {
    sqlx::query_scalar(
        "SELECT ARRAY(SELECT b.id FROM browse_item b WHERE b.library_id=l.id
         AND b.kind IN ('movie','tv','anime','book','audiobook')
         ORDER BY b.added_at DESC,b.id DESC LIMIT $2 OFFSET $3)
         FROM unnest($1::uuid[]) WITH ORDINALITY l(id,n) ORDER BY n",
    )
    .bind(ids)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// The largest collections first, and how many there are.
async fn collection_shelf(
    pool: &PgPool,
    libs: &[Uuid],
    roots: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<CollectionRow>)> {
    let rows=sqlx::query_as::<_,(String,String,i64,Uuid,i64)>(
        "SELECT collection_id,min(collection_name),count(*),
         (array_agg(id ORDER BY year NULLS LAST,id))[1],count(*) OVER ()
         FROM browse_item WHERE library_id=ANY($1) AND kind=ANY($2)
           AND collection_id IS NOT NULL AND collection_name IS NOT NULL
         GROUP BY collection_id ORDER BY count(*) DESC,min(collection_name),collection_id LIMIT $3 OFFSET $4")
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
) -> Result<Vec<Library>, ApiError> {
    let group = DashboardGroup::read(f)?;
    Ok(sqlx::query_as(
        "SELECT l.id,l.name,l.kind,count(b.id) AS roots FROM library_access g
         JOIN library l ON l.id=g.library_id
         LEFT JOIN browse_item b ON b.library_id=l.id AND b.parent_id IS NULL
         WHERE g.account_id=$1 AND l.kind=ANY($2) GROUP BY l.id ORDER BY lower(l.name),l.id",
    )
    .bind(user)
    .bind(group.libraries())
    .fetch_all(pool)
    .await?)
}

pub(super) async fn roulette(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    f: &Browse,
) -> Result<Vec<Uuid>, ApiError> {
    let group = DashboardGroup::read(f)?;
    if f.offset != 0 || f.limit.is_some_and(|n| n != 1) {
        return Err(invalid());
    }
    Ok(sqlx::query_scalar(concat!(
        include_str!("unstarted.sql"),
        " SELECT id FROM candidates ORDER BY random() LIMIT 1"
    ))
    .bind(user)
    .bind(libs)
    .bind(group.roots())
    .fetch_all(pool)
    .await?)
}

// Rank unseen titles by overlap with genres in recent activity. With no
// overlap, use rated titles and label the shelf accordingly.
#[derive(sqlx::FromRow)]
struct Picks {
    personalized: bool,
    eligible: i64,
    total: i64,
    items: Vec<Uuid>,
}
async fn picks(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    group: DashboardGroup,
    offset: i64,
    limit: i64,
) -> sqlx::Result<Picks> {
    sqlx::query_as(concat!(include_str!("unstarted.sql"),
        ", recent AS (
            SELECT b.genres FROM activity a JOIN browse_item b USING(id)
            WHERE b.library_id=ANY($2) AND b.kind=ANY($3)
            ORDER BY a.touched DESC,b.id LIMIT 40
         ), interests AS (
            SELECT genre FROM recent CROSS JOIN LATERAL unnest(genres) genre
            GROUP BY genre ORDER BY count(*) DESC,genre LIMIT 5
         ), ranked AS (
            SELECT id,rating,added_at,genres && ARRAY(SELECT genre FROM interests) AS genre_match
            FROM candidates
         ), stats AS (
            SELECT count(*) AS eligible, count(*) FILTER(WHERE genre_match) matches,count(rating) rated, coalesce(bool_or(genre_match),false) AS personalized FROM ranked
         )
         SELECT personalized,eligible,CASE WHEN personalized THEN matches ELSE rated END AS total,ARRAY(
            SELECT id FROM ranked WHERE CASE WHEN personalized THEN genre_match ELSE rating IS NOT NULL END
            ORDER BY rating DESC NULLS LAST,added_at DESC,id LIMIT $4 OFFSET $5
         ) AS items FROM stats"))
        .bind(user).bind(libs).bind(group.roots()).bind(limit).bind(offset).fetch_one(pool).await
}

impl Dashboard {
    fn add(&mut self, page: &mut Page, section: DashboardSection, ids: Vec<Uuid>) {
        if ids.is_empty() {
            return;
        }
        page.put(&section.shelf, ids);
        self.sections.push(section);
    }

    async fn progress(
        &mut self,
        page: &mut Page,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
    ) -> sqlx::Result<()> {
        for &(id, title, kind, key) in self.group.continuing() {
            let ids =
                progress::continuing(pool, user, libs, &mut page.totals, &[kind], 0, 24).await?;
            let total = page
                .totals
                .get(&format!("in_progress_{key}"))
                .copied()
                .unwrap_or_default();
            self.summary.in_progress += total;
            self.add(
                page,
                DashboardSection::new(id, title, HomeLayout::Continue, total),
                ids,
            );
        }
        Ok(())
    }

    async fn collection_rows(
        &mut self,
        page: &mut Page,
        pool: &PgPool,
        libs: &[Uuid],
    ) -> sqlx::Result<()> {
        let (total, rows) = collection_shelf(pool, libs, self.group.roots(), 0, 16).await?;
        for row in rows {
            self.collections
                .push(DashboardCollection::new(self.group, self.library_id, row));
        }
        self.add(
            page,
            DashboardSection::new("collections", "Collections", HomeLayout::Collections, total),
            self.collections.iter().map(|c| c.cover_item_id).collect(),
        );
        Ok(())
    }
}

impl DashboardSection {
    fn new(id: &str, title: &str, layout: HomeLayout, total: i64) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            layout,
            total,
            shelf: id.into(),
            more: None,
        }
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
        let totals: Vec<(String, i64)> = sqlx::query_as(
            "SELECT kind,count(*) FROM browse_item WHERE library_id=ANY($1) GROUP BY kind",
        )
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.totals.extend(totals);
        dashboard.summary.titles = group
            .roots()
            .iter()
            .filter_map(|k| self.totals.get(*k))
            .sum();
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
        dashboard.progress(self, pool, user, libs).await?;
        let recommendations = picks(pool, user, libs, group, 0, 12).await?;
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
        for audio in [false, true] {
            let (name, roots, layout, total, id, title, saved) = if audio {
                if dashboard.summary.audiobooks == 0 {
                    continue;
                }
                (
                    "audiobooks",
                    &["audiobook"][..],
                    HomeLayout::Squares,
                    dashboard.summary.audiobooks,
                    "audiobooks",
                    "Audiobooks",
                    "saved-audiobooks",
                )
            } else {
                (
                    group.name(),
                    group.roots(),
                    HomeLayout::Posters,
                    dashboard.summary.titles,
                    "recent",
                    "Recently added",
                    "saved",
                )
            };
            let (count, kept) = saved_shelf(pool, user, libs, roots, 0, 16).await?;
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
            let items = recent_shelf(pool, libs, roots, 0, 16).await?;
            dashboard.add(
                self,
                DashboardSection::new(id, title, layout, total).more("library", name, f.library_id),
                items,
            );
        }
        dashboard.collection_rows(self, pool, libs).await?;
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
                    .more("library", name, Some(lib.id));
                    row.shelf = lib.id.to_string();
                    rows.push((lib.id, row));
                }
            }
        }
        if !rows.is_empty() {
            let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
            let shelves = library_shelves(pool, &ids, 0, 12).await?;
            for ((_, row), items) in rows.into_iter().zip(shelves) {
                dashboard.add(self, row, items);
            }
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
                    let picks = picks(pool, user, libs, group, offset, take).await?;
                    (picks.total, picks.items)
                }
                "saved" | "saved-audiobooks" => {
                    saved_shelf(pool, user, libs, roots, offset, take).await?
                }
                "recent" | "audiobooks" => (
                    sqlx::query_scalar(
                        "SELECT count(*) FROM browse_item WHERE library_id=ANY($1) AND kind=ANY($2)",
                    )
                    .bind(libs)
                    .bind(roots)
                    .fetch_one(pool)
                    .await?,
                    recent_shelf(pool, libs, roots, offset, take).await?,
                ),
                "collections" => {
                    let (total, rows) = collection_shelf(pool, libs, roots, offset, take).await?;
                    let collections: Vec<_> = rows
                        .into_iter()
                        .map(|row| DashboardCollection::new(group, f.library_id, row))
                        .collect();
                    let ids = collections.iter().map(|c| c.cover_item_id).collect();
                    self.collections = Some(collections);
                    (total, ids)
                }
                _ => {
                    // A library row exists only beside its group's other libraries.
                    let library = id
                        .strip_prefix("library-")
                        .and_then(|key| Uuid::parse_str(key).ok())
                        .and_then(|key| self.libraries.iter().find(|l| l.id == key))
                        .filter(|l| libs.contains(&l.id))
                        .ok_or_else(invalid)?;
                    let (total, key) = (library.roots, library.id);
                    let mut rows = library_shelves(pool, &[key], offset, take).await?;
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
