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
const MUSIC_ALL: SearchFilter = SearchFilter {
    id: "music_all",
    title: "All",
};
const ARTISTS: Group = group(
    "music",
    "Artists",
    SearchLayout::Artists,
    &["artist"],
    &["music"],
);
const ALBUMS: Group = group(
    "albums",
    "Albums",
    SearchLayout::Albums,
    &["album"],
    &["music"],
);
const SONGS: Group = group(
    "songs",
    "Tracks",
    SearchLayout::Tracks,
    &["track"],
    &["music"],
);
const PLAYLISTS: SearchFilter = SearchFilter {
    id: "playlists",
    title: "Playlists",
};
const MUSIC_GROUPS: &[Group] = &[SONGS, ALBUMS, ARTISTS];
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
    ARTISTS,
    ALBUMS,
    SONGS,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    playlists: Option<PlaylistResults>,
}

#[derive(Serialize, JsonSchema)]
struct PlaylistResults {
    total: i64,
    items: Vec<PlaylistHit>,
    more: Option<SearchDestination>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct PlaylistHit {
    id: Uuid,
    name: String,
    /// The songs in the playlist. A smart playlist has none until it is read.
    count: i64,
    /// Rules pick the songs: read them with view=smart.
    smart: bool,
    cover_item_id: Option<Uuid>,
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
    #[schemars(extend("const" = "library"))]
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
    #[schemars(extend("const" = "search"))]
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
    sort_key: &'static str,
    order: Direction,
    year_tie: bool,
    limit: u32,
}

impl Query<'_> {
    fn match_terms(&self, sql: &mut QueryBuilder<Postgres>) {
        // Keep the most selective pattern visible to the trigram index.
        sql.push(" AND b.search_terms LIKE ")
            .push_bind(&self.words[0])
            .push(" AND b.search_terms LIKE ALL(")
            .push_bind(&self.words)
            .push(")");
    }

    async fn media(&self, pool: &PgPool, group: &Group) -> Result<(i64, Vec<Uuid>), ApiError> {
        let artists = group.layout == SearchLayout::Artists;
        let merge_hits = !self.request.copies.hidden().is_empty();
        let mut sql = QueryBuilder::new("WITH ");
        if artists {
            // Look up artists and albums together, then rank each visible
            // artist once even if several of its albums matched the query.
            sql.push(
                "matching_artists AS (SELECT DISTINCT CASE WHEN b.kind='album'
                THEN b.parent_id ELSE b.id END AS artist_id FROM entities b",
            );
            scope(&mut sql, self.libraries, &["artist", "album"]);
            self.match_terms(&mut sql);
            sql.push("), ");
        }
        sql.push(if merge_hits {
            "raw_matches AS (SELECT b.id,"
        } else if artists {
            "hits AS MATERIALIZED (SELECT b.id,"
        } else {
            "hits AS NOT MATERIALIZED (SELECT b.id,"
        });
        if self.year_tie {
            sql.push(YEAR).push(" AS year,");
        }
        sql.push(self.sort_key).push(" AS sort_key,(");
        fold_sql(&mut sql, "b.display_title");
        sql.push("=")
            .push_bind(&self.term)
            .push(") AS exact FROM entities b");
        scope(&mut sql, self.libraries, group.kinds);
        restrict(&mut sql, self.request);
        if artists {
            sql.push(" AND b.id IN (SELECT artist_id FROM matching_artists)");
        } else {
            self.match_terms(&mut sql);
        }
        // Hits must be navigable. Avoid matching children of an unavailable parent.
        match group.layout {
            SearchLayout::Albums => {
                sql.push(
                    " AND EXISTS (SELECT FROM entities a WHERE a.id=b.parent_id AND a.available AND a.kind='artist')",
                );
            }
            SearchLayout::Tracks | SearchLayout::Episodes => {
                sql.push(
                    " AND EXISTS (SELECT FROM entities p JOIN entities g ON g.id=p.parent_id
                    WHERE p.id=b.parent_id AND p.available AND g.available AND ",
                )
                .push(if group.layout == SearchLayout::Tracks {
                    "p.kind='album' AND g.kind='artist')"
                } else {
                    "p.kind='season' AND g.kind='series')"
                });
            }
            _ => {}
        }
        // Keep count and page in one snapshot, including offsets past the end.
        sql.push(")");
        if merge_hits {
            self.request
                .copies
                .group_matches(&mut sql, true, self.year_tie, false);
        }
        let after = self.request.after;
        if let Some(after) = after {
            sql.push(", anchor AS (SELECT * FROM hits WHERE id=")
                .push_bind(after)
                .push(")");
        }
        sql.push(" SELECT count(*), ARRAY(SELECT page.id FROM hits page");
        if after.is_some() {
            sql.push(" CROSS JOIN anchor a WHERE page.exact<a.exact OR (page.exact=a.exact AND ");
            seek_after(&mut sql, self.order, |sql| {
                if self.year_tie {
                    sql.push(
                        "coalesce(page.year,0)<coalesce(a.year,0) OR (
                        page.year IS NOT DISTINCT FROM a.year AND page.id>a.id)",
                    );
                } else {
                    sql.push("page.id>a.id");
                }
            });
            sql.push(")");
        }
        sql.push(" ORDER BY page.exact DESC,page.sort_key")
            .push(self.order.sql())
            .push(" NULLS LAST,");
        if self.year_tie {
            sql.push("page.year DESC NULLS LAST,");
        }
        sql.push("page.id LIMIT ")
            .push_bind(i64::from(self.limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(")");
        sql.push(if after.is_some() {
            ",EXISTS(SELECT FROM anchor)"
        } else {
            ",true"
        });
        sql.push(" FROM hits");
        let (total, ids, anchor_found): (i64, Vec<Uuid>, bool) =
            sql.build_query_as().fetch_one(pool).await?;
        if !anchor_found {
            return Err(invalid());
        }
        Ok((total, ids))
    }

    async fn collections(
        &self,
        pool: &PgPool,
        group: &Group,
    ) -> sqlx::Result<(i64, Vec<CollectionHit>)> {
        // A matching member makes the collection discoverable. Its destination still contains all visible members.
        let mut sql = QueryBuilder::new(
            "WITH members AS (SELECT DISTINCT b.id,l.id AS collection_id,l.name,",
        );
        sql.push(COLLECTION_KEY)
            .push(" AS collection_key,")
            .push(YEAR)
            .push(
                " AS year,b.rating,b.added_at,
                    CASE b.kind WHEN 'movie' THEN 'movies' WHEN 'book' THEN 'books'
                    ELSE 'tv' END AS family, (",
            );
        fold_sql(&mut sql, "l.name");
        sql.push(" LIKE ALL(").push_bind(&self.words).push(")");
        if let Some(genre) = &self.request.genre {
            detail_filter(&mut sql, "genre", genre);
        }
        sql.push(
            ") AS matched FROM entities b JOIN list_items m ON m.entity_id=b.id
                  JOIN lists l ON l.id=m.list_id AND l.type='collection' AND l.name IS NOT NULL",
        );
        scope(&mut sql, self.libraries, group.kinds);
        sql.push("), hits AS (
              SELECT collection_id,collection_key,family,name,count(*) AS n,
                     (array_agg(id ORDER BY year NULLS LAST,id))[1] AS cover,
                     max(added_at) AS recent,min(year) AS first_year,max(year) AS last_year,max(rating) AS best
              FROM members GROUP BY collection_id,collection_key,family,name HAVING bool_or(matched)
            ) SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
              SELECT collection_key AS id,family,name,n AS count,cover FROM hits ORDER BY (");
        fold_sql(&mut sql, "name");
        sql.push("=").push_bind(&self.term).push(") DESC,");
        self.card_order(&mut sql);
        sql.push("name,collection_id,family LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(") row),'[]'::jsonb) FROM hits");
        let (total, SqlJson(rows)): (i64, SqlJson<Vec<CollectionRow>>) =
            sql.build_query_as().fetch_one(pool).await?;
        let hits = rows
            .into_iter()
            .map(|row| CollectionHit {
                more: CollectionDestination {
                    view: "library",
                    group: row.family,
                    collection: row.id.clone(),
                    sort: "title",
                    library_id: self.request.library_id,
                },
                id: row.id,
                name: row.name,
                count: row.count,
                cover_item_id: row.cover,
            })
            .collect();
        Ok((total, hits))
    }

    async fn people(&self, pool: &PgPool) -> sqlx::Result<(i64, Vec<PersonHit>)> {
        let mut sql = QueryBuilder::new(concat!(
            "WITH matches AS (
                SELECT p.id::text AS id,p.name,p.photo,
                       count(DISTINCT b.id) AS titles,max(b.added_at) AS recent,
                       min(", effective_year!("b"), ") AS first_year,
                       max(", effective_year!("b"), ") AS last_year,max(b.rating) AS best
                FROM people p JOIN credits c ON c.person_id=p.id JOIN entities b ON b.id=c.entity_id"
        ));
        scope(&mut sql, self.libraries, &["movie", "tv", "anime"]);
        sql.push(" AND c.role IN ('cast','crew') AND ");
        fold_sql(&mut sql, "p.name");
        sql.push(" LIKE ALL(").push_bind(&self.words).push(")");
        restrict(&mut sql, self.request);
        sql.push(
            " GROUP BY p.id)
             SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
                SELECT id,name,photo,titles FROM matches ORDER BY (",
        );
        fold_sql(&mut sql, "name");
        sql.push("=").push_bind(&self.term).push(") DESC,");
        self.card_order(&mut sql);
        sql.push("titles DESC,name,id LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(") row),'[]'::jsonb) FROM matches");
        let (count, SqlJson(people)): (i64, SqlJson<Vec<PersonHit>>) =
            sql.build_query_as().fetch_one(pool).await?;
        Ok((count, people))
    }

    async fn playlists(&self, pool: &PgPool, user: Uuid) -> sqlx::Result<(i64, Vec<PlaylistHit>)> {
        let mut sql = QueryBuilder::new(
            "WITH matches AS (SELECT l.id,coalesce(l.name,'Playlist') AS name,l.updated_at,l.rules IS NOT NULL AS smart FROM lists l
                WHERE l.type='playlist' AND l.account_id=",
        );
        sql.push_bind(user).push(" AND (");
        fold_sql(&mut sql, "l.name");
        sql.push(" LIKE ALL(")
            .push_bind(&self.words)
            .push(") OR EXISTS(SELECT FROM unnest(l.tags) AS t(tag) WHERE ");
        fold_sql(&mut sql, "t.tag");
        sql.push(" LIKE ALL(").push_bind(&self.words).push(")))");
        if self.request.library_id.is_some() {
            sql.push(
                " AND (l.rules IS NOT NULL OR EXISTS(SELECT FROM list_items m JOIN entities b ON b.id=m.entity_id
                WHERE m.list_id=l.id AND b.available AND b.kind='track' AND b.library_id=ANY(",
            )
            .push_bind(self.libraries)
            .push(")))");
        }
        sql.push("), cards AS (SELECT id,name,smart,(");
        fold_sql(&mut sql, "name");
        sql.push("=").push_bind(&self.term).push(") AS exact,")
            .push(if self.request.sort.as_deref() == Some("added") {
                "updated_at"
            } else {
                "NULL::timestamptz"
            })
            .push(" AS modified FROM matches ORDER BY exact DESC,modified DESC,lower(name),id LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(") SELECT count(*),coalesce((SELECT jsonb_agg(jsonb_build_object(
                        'id',c.id,'name',c.name,'count',m.count,'smart',c.smart,'cover_item_id',m.cover_item_id)
                        ORDER BY c.exact DESC,c.modified DESC,lower(c.name),c.id)
                FROM cards c CROSS JOIN LATERAL (
                    SELECT count(*) AS count,(array_agg(b.id ORDER BY i.position,i.id))[1] AS cover_item_id
                    FROM list_items i JOIN entities b ON b.id=i.entity_id
                    WHERE i.list_id=c.id AND b.available AND b.kind='track' AND b.library_id=ANY(")
            .push_bind(self.libraries)
            .push(")) m),'[]'::jsonb) FROM matches");
        let (total, SqlJson(hits)) = sql.build_query_as().fetch_one(pool).await?;
        Ok((total, hits))
    }

    fn card_order(&self, sql: &mut QueryBuilder<Postgres>) {
        let order = match self.request.sort.as_deref() {
            Some("title") => {
                fold_sql(sql, "name");
                ","
            }
            Some("added") => "recent DESC,",
            Some("oldest") => "first_year ASC NULLS LAST,",
            Some("rating") => "best DESC NULLS LAST,",
            _ => "last_year DESC NULLS LAST,",
        };
        sql.push(order);
    }
}

fn selected_groups(selected: &str, offset: u32) -> Result<&'static [Group], ApiError> {
    Ok(match selected {
        "all" if offset == 0 => GROUPS,
        "music_all" if offset == 0 => MUSIC_GROUPS,
        "tv" => std::slice::from_ref(&TV),
        "playlists" => &[],
        name => std::slice::from_ref(
            GROUPS
                .iter()
                .find(|g| g.filter.id == name)
                .ok_or_else(invalid)?,
        ),
    })
}

impl Page {
    pub(super) async fn search(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let selected = f.group.as_deref().unwrap_or(ALL.id);
        let music = selected == MUSIC_ALL.id || selected == PLAYLISTS.id;
        let all = selected == ALL.id || selected == MUSIC_ALL.id;
        let groups = selected_groups(selected, f.offset)?;
        let sort = f.sort.as_deref().unwrap_or("newest");
        if f.after.is_some()
            && (all
                || matches!(selected, "people" | "collections" | "playlists")
                || f.q.trim().is_empty())
        {
            return Err(invalid());
        }
        let (sort_key, order) = match sort {
            "added" => ("b.added_at", Direction::Desc),
            "newest" => (YEAR, Direction::Desc),
            "oldest" => (YEAR, Direction::Asc),
            "title" => ("b.sort_title", Direction::Asc),
            "rating" => ("b.rating", Direction::Desc),
            _ => return Err(invalid()),
        };
        let library_types: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT kind FROM libraries WHERE removed_at IS NULL AND id=ANY($1)",
        )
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
            sort_key,
            order,
            year_tie: sort == "added",
            limit,
        };
        let mut search = Search {
            group: selected.to_string(),
            total: 0,
            sections: Vec::new(),
            collections: Vec::new(),
            playlists: None,
            filters: std::iter::once(if music { MUSIC_ALL } else { ALL })
                .chain(
                    (if music { MUSIC_GROUPS } else { GROUPS })
                        .iter()
                        .filter(|g| {
                            library_types
                                .iter()
                                .any(|k| g.libraries.contains(&k.as_str()))
                        })
                        .map(|g| g.filter),
                )
                .chain(music.then_some(PLAYLISTS))
                .collect(),
        };
        let mut results = Vec::new();
        if music && !query.words.is_empty() && f.id.is_none() && f.genre.is_none() {
            let (total, items) = query.playlists(pool, user).await?;
            let next = f.offset + items.len() as u32;
            let has_more = !items.is_empty() && i64::from(next) < total;
            if !all && has_more {
                self.next_offset = Some(next);
            }
            search.total += total;
            search.playlists = Some(PlaylistResults {
                total,
                items,
                more: (all && has_more).then(|| SearchDestination {
                    view: "search",
                    group: PLAYLISTS.id,
                    q: f.q.clone(),
                    sort: sort.into(),
                    limit: PAGE_SIZE,
                    library_id: f.library_id,
                    genre: None,
                    id: None,
                }),
            });
        }
        if !query.words.is_empty() && !libs.is_empty() {
            for group in groups {
                let (total, size, shelf) = if group.layout == SearchLayout::Collections {
                    if f.id.is_some() {
                        continue;
                    }
                    let (total, hits) = query.collections(pool, group).await?;
                    self.put(
                        "collections",
                        hits.iter().map(|h| h.cover_item_id).collect(),
                    );
                    search.collections = hits;
                    (total, search.collections.len(), Some("collections"))
                } else if group.layout == SearchLayout::People {
                    let (total, people) = query.people(pool).await?;
                    self.people = people;
                    (total, self.people.len(), None)
                } else {
                    let (total, mut ids) = query.media(pool, group).await?;
                    if ids.len() > limit as usize {
                        ids.truncate(limit as usize);
                        if !all {
                            self.next_cursor = ids.last().copied();
                        }
                    }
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
                let more = if f.after.is_some() || i64::from(f.offset) + (size as i64) >= total {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_search_groups_preserve_global_search_and_page_separately() {
        let groups = selected_groups("music_all", 0).ok().unwrap();
        assert_eq!(
            groups.iter().map(|g| g.filter.id).collect::<Vec<_>>(),
            ["songs", "albums", "music"]
        );
        assert!(selected_groups("music_all", 1).is_err());
        assert!(selected_groups("playlists", 60).ok().unwrap().is_empty());
        assert!(
            selected_groups("all", 0)
                .ok()
                .unwrap()
                .iter()
                .any(|g| g.filter.id == "movies")
        );
    }
}
