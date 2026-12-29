//! Dedicated section dashboards. Bound each shelf independently of Home and
//! keep the complete library navigation available even when a shelf is absent.
use super::*;
use crate::http::say::Say;
use home::HomeLayout;

#[derive(Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DashboardGroup {
    Movies,
    Tv,
    Books,
}

impl DashboardGroup {
    pub fn read(f: &Browse) -> Result<Self, ApiError> {
        match f.group.as_deref() {
            Some("movies") => Ok(Self::Movies),
            Some("tv") => Ok(Self::Tv),
            Some("books") => Ok(Self::Books),
            _ => Err(invalid()),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::Tv => "tv",
            Self::Books => "books",
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            Self::Movies => "Movies",
            Self::Tv => "TV",
            Self::Books => "Books",
        }
    }
    pub fn libraries(self) -> &'static [&'static str] {
        match self {
            Self::Movies => &["movies"],
            Self::Tv => &["tv", "anime"],
            Self::Books => &["books", "audiobooks"],
        }
    }
    pub fn roots(self) -> &'static [&'static str] {
        match self {
            Self::Movies => &["movie"],
            Self::Tv => &["series"],
            Self::Books => &["book"],
        }
    }
    /// The Continue rows: section ID, title, progress kind and count key.
    pub fn continuing(self) -> &'static [(&'static str, &'static str, &'static str, &'static str)] {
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
pub struct Dashboard {
    pub group: DashboardGroup,
    pub title: String,
    pub library_id: Option<Uuid>,
    pub hero: Vec<Uuid>,
    pub empty: Option<DashboardEmpty>,
    pub summary: DashboardSummary,
    pub roulette: Option<Roulette>,
    pub sections: Vec<DashboardSection>,
    pub collections: Vec<DashboardCollection>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DashboardEmpty {
    NoGrants,
    NoTitles,
}

#[derive(Default, Serialize, JsonSchema)]
pub struct DashboardSummary {
    pub titles: i64,
    pub in_progress: i64,
    pub saved: i64,
    pub episodes: i64,
    pub audiobooks: i64,
}

#[derive(Serialize, JsonSchema)]
pub struct Roulette {
    #[schemars(extend("const" = "shuffle"))]
    pub view: &'static str,
    pub filter: &'static str,
    pub group: DashboardGroup,
    pub library_id: Option<Uuid>,
    pub limit: u8,
}

#[derive(Serialize, JsonSchema)]
pub struct Destination {
    #[schemars(extend("enum" = ["library", "saved"]))]
    pub view: &'static str,
    pub group: &'static str,
    pub sort: &'static str,
    pub library_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct DashboardSection {
    pub id: String,
    pub title: String,
    /// The title for other languages. Null when it has no value inside.
    pub title_say: Option<Say>,
    pub layout: HomeLayout,
    pub shelf: String,
    pub total: i64,
    pub more: Option<Destination>,
}

#[derive(Serialize, JsonSchema)]
pub struct DashboardCollection {
    pub id: String,
    pub name: String,
    pub count: i64,
    pub cover_item_id: Uuid,
    pub more: Destination,
}

/// A collection's ID, name, size and first title.
pub type CollectionRow = (String, String, i64, Uuid);

impl DashboardCollection {
    pub fn new(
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
pub async fn saved_shelf(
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
                SELECT FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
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
pub async fn recent_shelf(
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
pub async fn library_shelves(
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
pub fn collection_order(sort: Option<&str>, order: Option<Direction>) -> Result<String, ApiError> {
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
pub async fn collection_shelf(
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
        "{}{ordered}{}{age} GROUP BY l.id,l.collection_key,l.name ORDER BY {order} LIMIT $3 OFFSET $4",
        "SELECT coalesce(l.collection_key,l.id::text),l.name,coalesce((SELECT nullif(count(*),0) FROM collection_orders o JOIN collection_slots i ON o.category='viewing' AND i.category='viewing' AND i.view_order_id=o.id
             WHERE o.list_id=l.id AND o.position=0 AND ",
        concat!("),count(DISTINCT b.id)),
         (array_agg(b.id ORDER BY ", "b.year", " NULLS LAST,b.id))[1],count(*) OVER ()
         FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id JOIN entities b ON b.id=m.entity_id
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

pub async fn libraries(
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
pub async fn roulette(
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
          WHERE ($4::text IS NULL OR EXISTS(SELECT FROM entity_fields d
                  WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='genre' AND octet_length(d.value)<=2500
                    AND d.value=$4))
            AND ($9::text IS NULL OR EXISTS(SELECT FROM entity_fields d
                  WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='keyword' AND lower(d.value)=lower($9)))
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
pub struct Picks {
    pub personalized: bool,
    pub eligible: i64,
    pub total: i64,
    pub items: Vec<Uuid>,
}
pub async fn picks(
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
            SELECT d.value FROM recent r JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=r.id AND d.key='genre'
            GROUP BY d.value ORDER BY count(*) DESC,d.value LIMIT 5
         ), matched AS MATERIALIZED (
            -- One probe of the lookup index per interest. A test per candidate
            -- is estimated so high that PostgreSQL compiles it, which costs more
            -- than the query.
            SELECT DISTINCT entity_id FROM entity_fields
            WHERE field_type='detail' AND key='genre' AND octet_length(value)<=2500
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
    pub fn add(&mut self, page: &mut Page, section: DashboardSection, ids: Vec<Uuid>) {
        if ids.is_empty() {
            return;
        }
        page.put(&section.shelf, ids);
        self.sections.push(section);
    }

    pub async fn recommendation_rows(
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

    pub fn collection_rows(&mut self, page: &mut Page, total: i64, rows: Vec<CollectionRow>) {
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
    pub fn new(id: &str, title: &str, layout: HomeLayout, total: i64) -> Self {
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

    pub fn say(mut self, say: Option<Say>) -> Self {
        self.title_say = say;
        self
    }

    pub fn more(
        mut self,
        view: &'static str,
        group: &'static str,
        library_id: Option<Uuid>,
    ) -> Self {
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
