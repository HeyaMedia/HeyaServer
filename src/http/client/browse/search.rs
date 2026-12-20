//! Search returns a bounded overview or one independently paged group.
//! Match against the local browse index before hydrating any display records.
use super::*;

const PREVIEW: u32 = 12;
const PAGE_SIZE: u32 = 60;

#[derive(Clone, Copy, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum SearchLayout {
    Posters,
    Artists,
    Albums,
    Audiobooks,
    Episodes,
    Tracks,
    People,
    Collections,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
struct SearchFilter {
    id: &'static str,
    title: &'static str,
}

struct Group {
    filter: SearchFilter,
    layout: SearchLayout,
    kinds: &'static [&'static str],
    libraries: &'static [&'static str],
}

const fn group(
    id: &'static str,
    title: &'static str,
    layout: SearchLayout,
    kinds: &'static [&'static str],
    libraries: &'static [&'static str],
) -> Group {
    Group {
        filter: SearchFilter { id, title },
        layout,
        kinds,
        libraries,
    }
}

const ALL: SearchFilter = SearchFilter {
    id: "all",
    title: "All",
};
const GROUPS: &[Group] = &[
    group(
        "movies",
        "Movies",
        SearchLayout::Posters,
        &["movie"],
        &["movies"],
    ),
    group("series", "TV", SearchLayout::Posters, &["tv"], &["tv"]),
    group(
        "anime",
        "Anime",
        SearchLayout::Posters,
        &["anime"],
        &["anime"],
    ),
    group(
        "episodes",
        "Episodes",
        SearchLayout::Episodes,
        &["episode"],
        &["tv", "anime"],
    ),
    group(
        "music",
        "Artists",
        SearchLayout::Artists,
        &["artist"],
        &["music"],
    ),
    group(
        "albums",
        "Albums",
        SearchLayout::Albums,
        &["album"],
        &["music"],
    ),
    group(
        "songs",
        "Tracks",
        SearchLayout::Tracks,
        &["track"],
        &["music"],
    ),
    group(
        "books",
        "Books",
        SearchLayout::Posters,
        &["book"],
        &["books"],
    ),
    group(
        "audiobooks",
        "Audiobooks",
        SearchLayout::Audiobooks,
        &["audiobook"],
        &["audiobooks"],
    ),
    group(
        "people",
        "People",
        SearchLayout::People,
        &[],
        &["movies", "tv", "anime"],
    ),
    group(
        "collections",
        "Collections",
        SearchLayout::Collections,
        &["movie", "tv", "anime", "book"],
        &["movies", "tv", "anime", "books"],
    ),
];
// The existing TV library filter includes anime. The overview keeps the two rows separate.
const TV: Group = group(
    "tv",
    "TV",
    SearchLayout::Posters,
    &["tv", "anime"],
    &["tv", "anime"],
);

#[derive(Serialize, JsonSchema)]
pub(super) struct Search {
    group: String,
    total: i64,
    sections: Vec<SearchSection>,
    filters: Vec<SearchFilter>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    collections: Vec<CollectionHit>,
}

#[derive(Serialize, JsonSchema)]
struct CollectionHit {
    id: String,
    name: String,
    count: i64,
    cover_item_id: Uuid,
    more: CollectionDestination,
}

#[derive(Deserialize)]
struct CollectionRow {
    id: String,
    family: String,
    name: String,
    count: i64,
    cover: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct CollectionDestination {
    view: &'static str,
    group: String,
    collection: String,
    sort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    library_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct SearchSection {
    #[serde(flatten)]
    filter: SearchFilter,
    layout: SearchLayout,
    shelf: Option<&'static str>,
    total: i64,
    more: Option<SearchDestination>,
}

#[derive(Serialize, JsonSchema)]
struct SearchDestination {
    view: &'static str,
    group: &'static str,
    q: String,
    sort: String,
    limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    library_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
}

struct Query<'a> {
    request: &'a Browse,
    libraries: &'a [Uuid],
    term: String,
    words: Vec<String>,
    order: &'static str,
    limit: u32,
}

impl Query<'_> {
    async fn media(&self, pool: &PgPool, group: &Group) -> sqlx::Result<(i64, Vec<Uuid>)> {
        let mut sql = QueryBuilder::new(
            "WITH hits AS NOT MATERIALIZED (
            SELECT b.id,b.title,b.sort_title,b.year,b.rating,b.added_at FROM browse_item b",
        );
        scope(&mut sql, self.libraries, group.kinds);
        restrict(&mut sql, self.request);
        // Keep the most selective pattern visible to the trigram index.
        sql.push(" AND ((b.terms LIKE ")
            .push_bind(&self.words[0])
            .push(" AND b.terms LIKE ALL(")
            .push_bind(&self.words)
            .push("))");
        if group.layout == SearchLayout::Artists {
            sql.push(
                " OR EXISTS (SELECT FROM browse_item a WHERE a.kind='album'
                AND a.parent_id=b.id AND a.library_id=b.library_id AND a.terms LIKE ",
            )
            .push_bind(&self.words[0])
            .push(" AND a.terms LIKE ALL(")
            .push_bind(&self.words)
            .push("))");
        }
        sql.push(")");
        // Hits must be navigable. Avoid matching children of an unavailable parent.
        match group.layout {
            SearchLayout::Albums => {
                sql.push(
                    " AND EXISTS (SELECT FROM browse_item a WHERE a.id=b.parent_id
                    AND a.library_id=b.library_id AND a.kind='artist')",
                );
            }
            SearchLayout::Tracks | SearchLayout::Episodes => {
                sql.push(" AND EXISTS (SELECT FROM browse_item p JOIN browse_item g ON g.id=p.parent_id
                    WHERE p.id=b.parent_id AND p.library_id=b.library_id AND g.library_id=b.library_id AND ")
                   .push(if group.layout == SearchLayout::Tracks {
                       "p.kind='album' AND g.kind='artist')"
                   } else {
                       "p.kind='season' AND g.kind IN ('tv','anime'))"
                   });
            }
            _ => {}
        }
        // Keep count and page in one snapshot, including offsets past the end.
        sql.push(
            ") SELECT count(*), ARRAY(SELECT id FROM hits
            ORDER BY (browse_fold(title)=",
        )
        .push_bind(&self.term)
        .push(") DESC,")
        .push(self.order)
        .push(",id LIMIT ")
        .push_bind(i64::from(self.limit))
        .push(" OFFSET ")
        .push_bind(i64::from(self.request.offset))
        .push(") FROM hits");
        sql.build_query_as().fetch_one(pool).await
    }

    async fn collections(&self, pool: &PgPool, group: &Group) -> sqlx::Result<(i64, Vec<CollectionHit>)> {
        // Match a visible label, then count the complete destination, including
        // members whose enrichment has an older label or only the collection ID.
        let mut sql = QueryBuilder::new(
            "WITH members AS (
                SELECT b.id,b.collection_id,b.collection_name,b.year,b.rating,b.added_at,
                    CASE b.kind WHEN 'movie' THEN 'movies' WHEN 'book' THEN 'books'
                    ELSE 'tv' END AS family,
                    (browse_fold(b.collection_name) LIKE ALL(",
        );
        sql.push_bind(&self.words).push(")");
        if let Some(genre) = &self.request.genre {
            sql.push(" AND ").push_bind(genre).push("=ANY(b.genres)");
        }
        sql.push(") AS matched FROM browse_item b");
        scope(&mut sql, self.libraries, group.kinds);
        sql.push(" AND b.collection_id IS NOT NULL AND length(b.collection_id) BETWEEN 1 AND 256
            ), hits AS (
              SELECT collection_id,family,min(collection_name) FILTER (WHERE matched) AS name,
                     count(*) AS n,(array_agg(id ORDER BY year NULLS LAST,id))[1] AS cover,
                     max(added_at) AS recent,min(year) AS first_year,max(year) AS last_year,max(rating) AS best
              FROM members GROUP BY collection_id,family HAVING bool_or(matched)
            ) SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
              SELECT collection_id AS id,family,name,n AS count,cover FROM hits
              ORDER BY (browse_fold(name)=")
            .push_bind(&self.term)
            .push(") DESC,")
            .push(match self.request.sort.as_deref() {
                Some("title") => "browse_fold(name),",
                Some("added") => "recent DESC,",
                Some("oldest") => "first_year ASC NULLS LAST,",
                Some("rating") => "best DESC NULLS LAST,",
                _ => "last_year DESC NULLS LAST,",
            })
            .push("name,collection_id,family LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ").push_bind(i64::from(self.request.offset))
            .push(") row),'[]'::jsonb) FROM hits");
        let (total, SqlJson(rows)): (i64, SqlJson<Vec<CollectionRow>>) =
            sql.build_query_as().fetch_one(pool).await?;
        let hits = rows.into_iter().map(|row| {
            CollectionHit {
                more: CollectionDestination {
                    view: "library", group: row.family, collection: row.id.clone(), sort: "title",
                    library_id: self.request.library_id,
                },
                id: row.id, name: row.name, count: row.count, cover_item_id: row.cover,
            }
        }).collect();
        Ok((total, hits))
    }

    async fn people(&self, pool: &PgPool) -> sqlx::Result<(i64, Vec<PersonHit>)> {
        let mut sql = QueryBuilder::new(
            "WITH matches AS (
                SELECT c.person AS id, min(c.name) AS name, max(c.credit->>'photo') AS photo,
                       count(DISTINCT b.id) AS titles, max(b.added_at) AS recent,
                       min(b.year) AS first_year,max(b.year) AS last_year,max(b.rating) AS best
                FROM browse_credit c JOIN browse_item b ON ",
        );
        sql.push(CREDIT_MATCH)
            .push(" WHERE b.library_id=ANY(")
            .push_bind(self.libraries)
            .push(") AND c.terms LIKE ")
            .push_bind(&self.words[0])
            .push(" AND c.terms LIKE ALL(")
            .push_bind(&self.words)
            .push(")");
        restrict(&mut sql, self.request);
        sql.push(
            " GROUP BY c.person)
             SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
                SELECT id,name,photo,titles FROM matches ORDER BY (browse_fold(name)=",
        )
        .push_bind(&self.term)
        .push(") DESC,")
        .push(match self.request.sort.as_deref() {
            Some("title") => "browse_fold(name),",
            Some("added") => "recent DESC,",
            Some("oldest") => "first_year ASC NULLS LAST,",
            Some("rating") => "best DESC NULLS LAST,",
            _ => "last_year DESC NULLS LAST,",
        })
        .push("titles DESC,name,id LIMIT ")
        .push_bind(i64::from(self.limit))
        .push(" OFFSET ")
        .push_bind(i64::from(self.request.offset))
        .push(") row),'[]'::jsonb) FROM matches");
        let (count, SqlJson(people)): (i64, SqlJson<Vec<PersonHit>>) =
            sql.build_query_as().fetch_one(pool).await?;
        Ok((count, people))
    }
}

impl Page {
    pub(super) async fn search(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let selected = f.group.as_deref().unwrap_or("all");
        let all = selected == ALL.id;
        let groups = match selected {
            "all" if f.offset == 0 => GROUPS,
            "tv" => std::slice::from_ref(&TV),
            name => std::slice::from_ref(
                GROUPS
                    .iter()
                    .find(|g| g.filter.id == name)
                    .ok_or_else(invalid)?,
            ),
        };
        let sort = f.sort.as_deref().unwrap_or("newest");
        let order = match sort {
            "added" => "added_at DESC,year DESC NULLS LAST",
            "newest" => "year DESC NULLS LAST",
            "oldest" => "year ASC NULLS LAST",
            "title" => "sort_title",
            "rating" => "rating DESC NULLS LAST",
            _ => return Err(invalid()),
        };
        let library_types: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT kind FROM library WHERE id=ANY($1)")
                .bind(libs)
                .fetch_all(pool)
                .await?;
        let (term, words) = search_words(pool, &f.q).await?;
        let limit = f
            .limit
            .unwrap_or(PAGE_SIZE)
            .clamp(1, if all { PREVIEW } else { 100 });
        let query = Query {
            request: f,
            libraries: libs,
            term,
            words,
            order,
            limit,
        };
        let mut search = Search {
            group: selected.to_string(),
            total: 0,
            sections: Vec::new(),
            collections: Vec::new(),
            filters: std::iter::once(ALL)
                .chain(
                    GROUPS
                        .iter()
                        .filter(|g| {
                            library_types
                                .iter()
                                .any(|k| g.libraries.contains(&k.as_str()))
                        })
                        .map(|g| g.filter),
                )
                .collect(),
        };
        let mut results = Vec::new();
        if !query.words.is_empty() && !libs.is_empty() {
            for group in groups {
                let (total, size, shelf) = if group.layout == SearchLayout::Collections {
                    if f.id.is_some() {
                        continue;
                    }
                    let (total, hits) = query.collections(pool, group).await?;
                    self.put("collections", hits.iter().map(|h| h.cover_item_id).collect());
                    search.collections = hits;
                    (total, search.collections.len(), Some("collections"))
                } else if group.layout == SearchLayout::People {
                    let (total, people) = query.people(pool).await?;
                    self.people = people;
                    (total, self.people.len(), None)
                } else {
                    let (total, ids) = query.media(pool, group).await?;
                    let size = ids.len();
                    // Keep the original root shelf for existing clients. A
                    // single-group page always exposes its IDs as results.
                    if !all || matches!(group.layout, SearchLayout::Posters | SearchLayout::Artists)
                    {
                        results.extend_from_slice(&ids);
                    }
                    if all {
                        self.put(group.kinds[0], ids);
                    }
                    (
                        total,
                        size,
                        Some(if all { group.kinds[0] } else { "results" }),
                    )
                };
                search.total += total;
                if size == 0 {
                    continue;
                }
                let more = if i64::from(f.offset) + (size as i64) >= total {
                    None
                } else if all {
                    Some(SearchDestination {
                        view: "search",
                        group: group.filter.id,
                        q: f.q.clone(),
                        sort: sort.into(),
                        limit: PAGE_SIZE,
                        library_id: f.library_id,
                        genre: f.genre.clone(),
                        id: f.id,
                    })
                } else {
                    self.next_offset = Some(f.offset + size as u32);
                    None
                };
                search.sections.push(SearchSection {
                    filter: group.filter,
                    layout: group.layout,
                    shelf,
                    total,
                    more,
                });
            }
        }
        self.put("results", results);
        self.total = Some(search.total);
        self.search = Some(search);
        Ok(())
    }
}
