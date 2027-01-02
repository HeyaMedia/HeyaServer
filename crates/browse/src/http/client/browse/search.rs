//! Search returns a bounded overview or one independently paged group.
//! Match against the local browse index before hydrating any display records.
use super::*;
use futures_util::{StreamExt, TryStreamExt};

mod matching;
mod meaning;
pub use meaning::{VideoMatches, video_matches};
mod top;
use ::server::http::client::browse::{COLLECTION_KEY, YEAR, search::*};
use ::server::not_covered;
use matching::{Close, Terms};
use sqlx::{Postgres, types::Json as SqlJson};
use top::Candidate;

const PREVIEW: u32 = 12;
const PAGE_SIZE: u32 = 60;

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
    "Songs",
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
    group(
        "music_videos",
        "Music videos",
        SearchLayout::Posters,
        &["music_video"],
        &["music_videos"],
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

struct Query<'a> {
    request: &'a Browse,
    libraries: &'a [Uuid],
    terms: Terms,
    close: Close,
    /// The default sort ranks by how well a result fits. A chosen sort only
    /// keeps exact titles first and close spellings last.
    ranked: bool,
    sort_key: &'static str,
    order: Direction,
    year_tie: bool,
    limit: u32,
}

enum Found {
    Media(Hits),
    People(i64, Vec<PersonHit>),
    Collections(i64, Vec<CollectionHit>),
}

/// The first hits of a group of titles.
struct Hits {
    total: i64,
    /// More hits than [`TOTAL_CAP`]: they were not all counted.
    capped: bool,
    ids: Vec<Uuid>,
    /// Well known titles whose names may fit, for `top`.
    famous: Vec<Uuid>,
}

/// How far a group counts its hits when its page did not need them all.
const TOTAL_CAP: i64 = 500;

impl Query<'_> {
    fn match_terms(&self, sql: &mut QueryBuilder<Postgres>) {
        if self.close.ids.is_empty() {
            sql.push(" AND ");
            self.terms.matches(sql);
        } else {
            sql.push(" AND (");
            self.terms.matches(sql);
            sql.push(" OR b.id=ANY(")
                .push_bind(self.close.ids.clone())
                .push("))");
        }
    }

    /// The rank of the row in `id`: what `exact` pushes when the row holds the
    /// words, as `holds` tells, and else its close spelling rank.
    fn rank(
        sql: &mut QueryBuilder<Postgres>,
        id: &str,
        ids: &[Uuid],
        ranks: &[i32],
        holds: impl FnOnce(&mut QueryBuilder<Postgres>),
        exact: impl Fn(&mut QueryBuilder<Postgres>),
    ) {
        if ids.is_empty() {
            exact(sql);
            return;
        }
        sql.push("CASE WHEN ");
        holds(sql);
        sql.push(" THEN ");
        exact(sql);
        sql.push(" ELSE coalesce((")
            .push_bind(ranks.to_vec())
            .push("::int[])[array_position(")
            .push_bind(ids.to_vec())
            .push("::uuid[],")
            .push(id)
            .push(")],");
        // An artist found by an album need not hold the words itself.
        exact(sql);
        sql.push(") END");
    }

    /// The rank of a name in `expression` among people or collections.
    fn name_rank(&self, sql: &mut QueryBuilder<Postgres>, expression: &str) {
        if self.ranked {
            self.terms.title_rank(sql, expression, |sql| {
                sql.push("5");
            });
        } else {
            sql.push("CASE WHEN ");
            self.terms.exact(sql, expression);
            sql.push(" THEN 0 ELSE 1 END");
        }
    }

    async fn find(
        &self,
        pool: &PgPool,
        group: &Group,
        ranked_groups: bool,
    ) -> Result<Option<Found>, ApiError> {
        Ok(Some(match group.layout {
            SearchLayout::Collections if self.request.id.is_some() => return Ok(None),
            SearchLayout::Collections => {
                let (total, hits) = self.collections(pool, group).await?;
                Found::Collections(total, hits)
            }
            SearchLayout::People => {
                let (total, people) = self.people(pool).await?;
                Found::People(total, people)
            }
            _ => {
                // A first page in the default order can miss an old and well
                // known title, so films, shows and artists name those too.
                let famous = ranked_groups
                    && matches!(group.layout, SearchLayout::Posters | SearchLayout::Artists);
                Found::Media(self.media(pool, group, famous).await?)
            }
        }))
    }

    /// Whether a first page can come from the titles that start with the query.
    /// These are ranks 0 to 2, so when they alone fill the page it is the page
    /// that ranking every hit would give. Films, shows and artists name well
    /// known titles for `top` and need every hit for that.
    fn starts_fill(&self, group: &Group, famous: bool) -> bool {
        self.ranked
            && !famous
            && self.request.offset == 0
            && self.request.after.is_none()
            && self.close.ids.is_empty()
            && self.terms.has_start()
            && matches!(
                group.layout,
                SearchLayout::Albums | SearchLayout::Tracks | SearchLayout::Episodes
            )
    }

    async fn media(&self, pool: &PgPool, group: &Group, famous: bool) -> Result<Hits, ApiError> {
        if self.starts_fill(group, famous)
            && let Some(hits) = self.starting(pool, group).await?
        {
            return Ok(hits);
        }
        let mut sql = QueryBuilder::new("WITH ");
        self.hits(&mut sql, group, famous, false);
        self.page(pool, sql, famous).await
    }

    /// The first page from the titles that start with the query, and the hits
    /// counted up to the cap. `None` when those titles do not fill the page.
    async fn starting(&self, pool: &PgPool, group: &Group) -> Result<Option<Hits>, ApiError> {
        let mut sql = QueryBuilder::new("WITH ");
        self.hits(&mut sql, group, false, true);
        let mut hits = self.page(pool, sql, false).await?;
        if hits.ids.len() <= self.limit as usize {
            return Ok(None);
        }
        // Copies count once. So read far enough past the cap for them.
        let merge = !self.request.copies.hidden().is_empty();
        let rows = if merge { 2 * TOTAL_CAP } else { TOTAL_CAP + 1 };
        let mut sql = QueryBuilder::new("WITH raw_matches AS (SELECT b.id FROM entities b");
        self.filters(&mut sql, group, false);
        sql.push(" LIMIT ").push_bind(rows).push(")");
        if merge {
            let (copies, shown) = self.request.copies.pairs();
            sql.push(
                " SELECT count(DISTINCT coalesce(a.winner,r.id)),count(*) FROM raw_matches r
                    LEFT JOIN unnest(",
            )
            .push_bind(copies)
            .push("::uuid[],")
            .push_bind(shown)
            .push("::uuid[]) AS a(id,winner) ON a.id=r.id");
        } else {
            sql.push(" SELECT count(*),count(*) FROM raw_matches");
        }
        let mut tx = matching::planned(pool).await?;
        let (total, read): (i64, i64) = sql.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let cut = read == rows;
        if cut && total < TOTAL_CAP {
            return Ok(None);
        }
        hits.capped = total > TOTAL_CAP || cut;
        hits.total = total.min(TOTAL_CAP);
        Ok(Some(hits))
    }

    /// Whether an artist is also found by the title of an album. Not for one
    /// letter: nearly every artist has such an album, nobody looks for one that
    /// way, and it reads every album title of the libraries.
    fn through_albums(&self, group: &Group) -> bool {
        group.layout == SearchLayout::Artists && !self.terms.one_letter()
    }

    /// The rows of the group that hold the query and may be shown.
    fn filters(&self, sql: &mut QueryBuilder<Postgres>, group: &Group, starts: bool) {
        scope(sql, self.libraries, group.kinds, &self.request.copies);
        restrict(sql, self.request);
        if starts {
            self.terms.starting(sql, group.kinds);
        }
        if self.through_albums(group) {
            sql.push(" AND b.id IN (SELECT artist_id FROM matching_artists)");
        } else {
            self.match_terms(sql);
        }
        // Hits must be navigable. Avoid matching children of an unavailable parent.
        // Hardly any parent is unavailable, so leave out those few instead of
        // looking up the parents of every hit.
        match group.layout {
            SearchLayout::Albums => {
                sql.push(
                    " AND b.parent_id<>ALL(ARRAY(
                        SELECT id FROM entities WHERE kind='artist' AND NOT available))",
                );
            }
            SearchLayout::Tracks | SearchLayout::Episodes => {
                let (parent, top) = if group.layout == SearchLayout::Tracks {
                    ("album", "artist")
                } else {
                    ("season", "series")
                };
                sql.push(format!(
                    " AND b.parent_id<>ALL(ARRAY(
                        SELECT id FROM entities WHERE kind='{parent}' AND NOT available
                        UNION ALL SELECT p.id FROM entities g JOIN entities p ON p.parent_id=g.id
                        WHERE g.kind='{top}' AND NOT g.available))"
                ));
            }
            _ => {}
        }
    }

    /// The ranked hits of the group as `hits`, after what stands in `sql`.
    fn hits(&self, sql: &mut QueryBuilder<Postgres>, group: &Group, famous: bool, starts: bool) {
        let artists = group.layout == SearchLayout::Artists;
        let merge_hits = !self.request.copies.hidden().is_empty();
        if self.through_albums(group) {
            // Look up artists and albums together, then rank each visible
            // artist once even if several of its albums matched the query.
            sql.push(
                "matching_artists AS (SELECT DISTINCT CASE WHEN b.kind='album'
                THEN b.parent_id ELSE b.id END AS artist_id FROM entities b",
            );
            scope(
                sql,
                self.libraries,
                &["artist", "album"],
                &self.request.copies,
            );
            // The index `entities_music_words` names the two kinds.
            sql.push(" AND b.kind IN ('artist','album')");
            self.match_terms(sql);
            sql.push("), ");
        }
        sql.push(if merge_hits {
            "raw_matches AS (SELECT b.id,"
        } else if artists || famous {
            "hits AS MATERIALIZED (SELECT b.id,"
        } else {
            "hits AS NOT MATERIALIZED (SELECT b.id,"
        });
        if self.year_tie {
            sql.push(YEAR).push(" AS year,");
        }
        sql.push(self.sort_key).push(" AS sort_key,");
        Self::rank(
            sql,
            "b.id",
            &self.close.ids,
            &self.close.ranks,
            |sql| self.terms.matches(sql),
            |sql| {
                if self.ranked {
                    self.terms.media_rank(sql);
                } else {
                    sql.push("CASE WHEN ");
                    self.terms.exact(sql, "b.display_title");
                    sql.push(" THEN 0 ELSE 1 END");
                }
            },
        );
        sql.push(" AS rank FROM entities b");
        self.filters(sql, group, starts);
        // Keep count and page in one snapshot, including offsets past the end.
        sql.push(")");
        if merge_hits {
            self.request
                .copies
                .group_matches(sql, true, self.year_tie, false);
        }
    }

    /// One page of `hits` with their count.
    async fn page(
        &self,
        pool: &PgPool,
        mut sql: QueryBuilder<Postgres>,
        famous: bool,
    ) -> Result<Hits, ApiError> {
        let after = self.request.after;
        if let Some(after) = after {
            sql.push(", anchor AS (SELECT * FROM hits WHERE id=")
                .push_bind(after)
                .push(")");
        }
        sql.push(" SELECT count(*), ARRAY(SELECT page.id FROM hits page");
        if after.is_some() {
            sql.push(" CROSS JOIN anchor a WHERE page.rank>a.rank OR (page.rank=a.rank AND ");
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
        sql.push(" ORDER BY page.rank,page.sort_key")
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
        // Ranks past 5 do not fit by name. Those of close spellings start at 100.
        sql.push(if famous {
            ",ARRAY(SELECT h.id FROM hits h JOIN entities e ON e.id=h.id WHERE h.rank<=5
                ORDER BY h.rank<>0,(SELECT d.value::bigint FROM entity_fields d
                    WHERE d.field_type='detail' AND d.entity_id=h.id AND d.key='rating_votes' AND d.ordinal=0
                        AND d.value~'^[0-9]{1,15}$') DESC NULLS LAST,e.rating DESC NULLS LAST,h.id
                LIMIT 20)"
        } else {
            ",'{}'::uuid[]"
        });
        sql.push(" FROM hits");
        let mut tx = matching::planned(pool).await?;
        let (total, ids, anchor_found, famous): (i64, Vec<Uuid>, bool, Vec<Uuid>) =
            sql.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        if !anchor_found {
            return Err(invalid());
        }
        Ok(Hits {
            total,
            capped: false,
            ids,
            famous,
        })
    }

    async fn collections(
        &self,
        pool: &PgPool,
        group: &Group,
    ) -> sqlx::Result<(i64, Vec<CollectionHit>)> {
        // A matching member makes the collection discoverable. Its destination still contains all visible members.
        // Find the lists by name first, so only their members are read.
        let mut sql = QueryBuilder::new(
            "WITH named AS MATERIALIZED (SELECT l.id,l.name,l.collection_key FROM lists l
                WHERE l.origin='saved' AND l.type='collection' AND l.name IS NOT NULL AND ",
        );
        self.terms.name_matches(&mut sql, "l.name");
        sql.push(not_covered!());
        sql.push("), members AS (SELECT DISTINCT b.id,l.id AS collection_id,l.name,");
        sql.push(COLLECTION_KEY)
            .push(" AS collection_key,")
            .push(YEAR)
            .push(
                " AS year,b.rating,b.added_at,
                    CASE b.kind WHEN 'movie' THEN 'movies' WHEN 'book' THEN 'books'
                    ELSE 'tv' END AS family, (true",
            );
        if let Some(genre) = &self.request.genre {
            detail_filter(&mut sql, "genre", genre);
        }
        sql.push(
            ") AS matched FROM entities b JOIN list_items m ON m.origin='saved' AND m.entity_id=b.id
                  JOIN named l ON l.id=m.list_id",
        );
        scope(&mut sql, self.libraries, group.kinds, &self.request.copies);
        // The length of a viewing order counts titles that an age limit may
        // close, so a limited account counts the films it sees.
        sql.push("), hits AS (
              SELECT collection_id,collection_key,family,name,
                     coalesce((SELECT nullif(count(*),0) FROM collection_orders o JOIN collection_slots i ON o.category='viewing' AND i.category='viewing' AND i.view_order_id=o.id
                         WHERE o.list_id=collection_id AND o.position=0 AND ")
            .push(if self.request.copies.age_limited() {
                "false"
            } else {
                "true"
            })
            .push("),count(*)) AS n,
                     (array_agg(id ORDER BY year NULLS LAST,id))[1] AS cover,
                     max(added_at) AS recent,min(year) AS first_year,max(year) AS last_year,max(rating) AS best
              FROM members GROUP BY collection_id,collection_key,family,name HAVING bool_or(matched)
            ) SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
              SELECT collection_key AS id,family,name,n AS count,cover FROM hits ORDER BY ");
        self.name_rank(&mut sql, "name");
        sql.push(",");
        self.card_order(&mut sql);
        sql.push("name,collection_id,family LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(") row),'[]'::jsonb) FROM hits");
        let mut tx = matching::planned(pool).await?;
        let (total, SqlJson(rows)): (i64, SqlJson<Vec<CollectionRow>>) =
            sql.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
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
        // Find the people by name first, then read the credits of those.
        let mut sql = QueryBuilder::new("WITH named AS MATERIALIZED (SELECT p.id,p.name,p.photo,");
        Self::rank(
            &mut sql,
            "p.id",
            &self.close.people,
            &self.close.people_ranks,
            |sql| self.terms.person_matches(sql),
            |sql| self.name_rank(sql, "p.name"),
        );
        sql.push(" AS rank FROM people p WHERE ");
        self.terms.person_matches(&mut sql);
        if !self.close.people.is_empty() {
            sql.push(" OR p.id=ANY(")
                .push_bind(self.close.people.clone())
                .push(")");
        }
        // From the few people who match to their credits. From the titles, a
        // first search read every credit of every film and series from disk.
        sql.push(
            "), seen AS MATERIALIZED (
                SELECT b.id,b.added_at,b.rating,b.year FROM entities b",
        );
        scope(
            &mut sql,
            self.libraries,
            &["movie", "tv", "anime"],
            &self.request.copies,
        );
        restrict(&mut sql, self.request);
        sql.push(
            "), matches AS (
                SELECT p.id::text AS id,p.name,p.photo,p.rank,
                       count(DISTINCT b.id) AS titles,max(b.added_at) AS recent,
                       min(b.year) AS first_year,max(b.year) AS last_year,
                       max(b.rating) AS best
                FROM named p CROSS JOIN LATERAL (SELECT c.entity_id FROM item_credits c
                    WHERE c.credit_type='person' AND c.person_id=p.id AND c.role IN ('cast','crew') OFFSET 0) c
                JOIN seen b ON b.id=c.entity_id",
        );
        sql.push(
            " GROUP BY p.id,p.name,p.photo,p.rank)
             SELECT count(*),coalesce((SELECT jsonb_agg(row) FROM (
                SELECT found.*,(SELECT coalesce(b.display_title,b.title)
                    FROM item_credits c JOIN entities b ON c.credit_type='person' AND b.id=c.entity_id
                    LEFT JOIN entity_fields v ON v.field_type='detail' AND v.entity_id=b.id AND v.key='rating_votes'",
        );
        // The title that a person is best known for, of those that the
        // account can see. Read for the people of the page only.
        scope(
            &mut sql,
            self.libraries,
            &["movie", "tv", "anime"],
            &self.request.copies,
        );
        sql.push(
            " AND c.person_id=found.id::uuid AND c.role IN ('cast','crew')
                    ORDER BY v.value::bigint DESC NULLS LAST,b.rating DESC NULLS LAST,b.title,b.id
                    LIMIT 1) AS known
                FROM (SELECT id,name,photo,titles FROM matches ORDER BY rank,",
        );
        self.card_order(&mut sql);
        sql.push("titles DESC,name,id LIMIT ")
            .push_bind(i64::from(self.limit))
            .push(" OFFSET ")
            .push_bind(i64::from(self.request.offset))
            .push(") found) row),'[]'::jsonb) FROM matches");
        let mut tx = matching::planned(pool).await?;
        let (count, SqlJson(people)): (i64, SqlJson<Vec<PersonHit>>) =
            sql.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        let people = people
            .into_iter()
            .map(|mut hit| {
                let id = Uuid::parse_str(&hit.id).ok();
                hit.photo = id
                    .zip(hit.photo)
                    .and_then(|(id, source)| super::super::person_portrait(id, &source));
                hit
            })
            .collect();
        Ok((count, people))
    }

    async fn playlists(&self, pool: &PgPool, user: Uuid) -> sqlx::Result<(i64, Vec<PlaylistHit>)> {
        let mut sql = QueryBuilder::new(
            "WITH matches AS (SELECT l.id,coalesce(l.name,'Playlist') AS name,l.updated_at,l.rules IS NOT NULL AS smart FROM lists l
                WHERE l.origin='saved' AND l.type='playlist' AND l.id IN (SELECT id FROM lists WHERE origin='saved' AND account_id=",
        );
        sql.push_bind(user)
            .push(" UNION ALL SELECT list_id FROM list_members WHERE account_id=")
            .push_bind(user)
            .push(") AND (");
        self.terms.name_matches(&mut sql, "l.name");
        sql.push(" OR EXISTS(SELECT FROM unnest(l.tags) AS t(tag) WHERE ");
        self.terms.name_matches(&mut sql, "t.tag");
        sql.push("))");
        if self.request.library_id.is_some() {
            sql.push(
                " AND (l.rules IS NOT NULL OR EXISTS(SELECT FROM list_items m JOIN entities b ON m.origin='saved' AND b.id=m.entity_id
                WHERE m.list_id=l.id AND b.available AND b.kind='track' AND b.library_id=ANY(",
            )
            .push_bind(self.libraries)
            .push(")))");
        }
        sql.push("), cards AS (SELECT id,name,smart,");
        self.terms.exact(&mut sql, "name");
        sql.push(" AS exact,")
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
                    FROM list_items i JOIN entities b ON i.origin='saved' AND b.id=i.entity_id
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

/// The same indexed song matches and order as Browse, without the page count
/// or a close-spelling search through other kinds of media.
pub async fn guest_songs(
    pool: &PgPool,
    host: Uuid,
    text: &str,
) -> Result<crate::http::guests::SearchIds, ApiError> {
    use crate::http::guests::SearchIds;
    let scope: Option<(Option<i16>, bool, Vec<Uuid>)> = sqlx::query_as(
        "SELECT a.max_age,a.show_unrated,ARRAY(SELECT g.library_id FROM library_access g
         JOIN libraries l ON l.id=g.library_id AND l.kind='music' AND l.removed_at IS NULL
         WHERE g.account_id=a.id) FROM accounts a WHERE a.id=$1 AND NOT a.disabled",
    )
    .bind(host)
    .fetch_optional(pool)
    .await?;
    let Some((max_age, show_unrated, libraries)) = scope else {
        return Ok(SearchIds::default());
    };
    let terms = Terms::new(pool, text).await?;
    if libraries.is_empty() || terms.is_empty() {
        return Ok(SearchIds::default());
    }
    let request = Browse {
        copies: copies::Copies::with_age(crate::rights::Age {
            max_age,
            show_unrated,
        }),
        ..Browse::default()
    };
    let mut tx = matching::planned(pool).await?;
    let mut ranked = Vec::new();
    for (group, limit) in [(&ARTISTS, 6), (&ALBUMS, 12), (&SONGS, 75)] {
        let mut sql = QueryBuilder::new("WITH ");
        guest_hits(&mut sql, &request, &libraries, terms.clone(), group, limit);
        ranked.push(sql.build_query_scalar().fetch_all(&mut *tx).await?);
    }
    tx.commit().await?;
    let mut ranked = ranked.into_iter();
    Ok(SearchIds {
        artists: ranked.next().unwrap_or_default(),
        albums: ranked.next().unwrap_or_default(),
        songs: ranked.next().unwrap_or_default(),
    })
}

fn guest_hits(
    sql: &mut QueryBuilder<Postgres>,
    request: &Browse,
    libraries: &[Uuid],
    terms: Terms,
    group: &Group,
    limit: u32,
) {
    let query = Query {
        request,
        libraries,
        terms,
        close: Close::default(),
        ranked: true,
        sort_key: YEAR,
        order: Direction::Desc,
        year_tie: false,
        limit,
    };
    query.hits(sql, group, false, false);
    sql.push(" SELECT id FROM hits ORDER BY rank,sort_key DESC NULLS LAST,id LIMIT ")
        .push_bind(i64::from(query.limit));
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

impl Screen {
    pub async fn search(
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
        let terms = Terms::new(pool, &f.q).await?;
        let close = if terms.is_empty() || selected == PLAYLISTS.id {
            Close::default()
        } else if sort == "newest"
            && matches!(selected, "all" | "movies" | "series" | "tv" | "anime")
            && library_types
                .iter()
                .any(|kind| matches!(kind.as_str(), "movies" | "tv" | "anime"))
        {
            let (close, hits) = tokio::join!(
                matching::close(pool, libs, f, &terms),
                meaning::find(pool, libs, f)
            );
            let mut close = close?;
            meaning::merge(&mut close, hits);
            close
        } else {
            matching::close(pool, libs, f, &terms).await?
        };
        let limit = f
            .limit
            .unwrap_or(PAGE_SIZE)
            .clamp(1, if all { PREVIEW } else { 100 });
        let query = Query {
            request: f,
            libraries: libs,
            terms,
            close,
            ranked: sort == "newest",
            sort_key,
            order,
            year_tie: sort == "added",
            limit,
        };
        let mut search = Search {
            group: selected.to_string(),
            total: 0,
            total_capped: false,
            sections: Vec::new(),
            collections: Vec::new(),
            playlists: None,
            close_only: false,
            top: None,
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
        if music && !query.terms.is_empty() && f.id.is_none() && f.genre.is_none() {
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
                score: None,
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
        if !query.terms.is_empty() && !libs.is_empty() {
            // The groups are independent. Read a few at a time and keep their order.
            let ranked_groups = all && f.offset == 0;
            let reads: Vec<_> = groups
                .iter()
                .map(|g| query.find(pool, g, ranked_groups))
                .collect();
            let found: Vec<Option<Found>> = futures_util::stream::iter(reads)
                .buffered(4)
                .try_collect()
                .await?;
            let mut matched_collections = 0;
            // What `top` and the scores are judged from, and the items of it.
            let mut shown: Vec<(&'static str, Uuid)> = Vec::new();
            for (group, found) in groups.iter().zip(found) {
                let Some(found) = found else {
                    continue;
                };
                let mut capped = false;
                let (total, size, shelf) = match found {
                    Found::Collections(total, hits) => {
                        matched_collections = total;
                        self.put(
                            "collections",
                            hits.iter().map(|h| h.cover_item_id).collect(),
                        );
                        search.collections = hits;
                        (total, search.collections.len(), Some("collections"))
                    }
                    Found::People(total, people) => {
                        self.people = people;
                        (total, self.people.len(), None)
                    }
                    Found::Media(Hits {
                        total,
                        capped: more_hits,
                        mut ids,
                        famous,
                    }) => {
                        capped = more_hits;
                        if ids.len() > limit as usize {
                            ids.truncate(limit as usize);
                            if !all {
                                self.next_cursor = ids.last().copied();
                            }
                        }
                        let size = ids.len();
                        if ranked_groups {
                            let of_group = ids.iter().chain(&famous);
                            shown.extend(of_group.map(|id| (group.filter.id, *id)));
                        }
                        // Keep the original root shelf for existing clients. A
                        // single-group page always exposes its IDs as results.
                        if !all
                            || matches!(group.layout, SearchLayout::Posters | SearchLayout::Artists)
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
                    }
                };
                search.total += total;
                search.total_capped |= capped;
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
                    total_capped: capped,
                    more,
                    score: None,
                });
            }
            if ranked_groups {
                let mut candidates: Vec<(&'static str, Candidate<'_>)> = shown
                    .iter()
                    .map(|(group, id)| (*group, Candidate::Item(*id)))
                    .collect();
                let people = self.people.iter().map(|p| ("people", Candidate::Person(p)));
                candidates.extend(people);
                candidates.extend(
                    search
                        .collections
                        .iter()
                        .map(|c| ("collections", Candidate::Collection(c))),
                );
                candidates.extend(
                    search
                        .playlists
                        .iter()
                        .flat_map(|p| &p.items)
                        .map(|p| (PLAYLISTS.id, Candidate::Playlist(p))),
                );
                let ranking = top::rank(pool, &f.q, &candidates).await?;
                for section in &mut search.sections {
                    section.score = ranking.best(section.filter.id).map(|hit| hit.score);
                }
                if let Some(playlists) = &mut search.playlists {
                    playlists.score = ranking.best(PLAYLISTS.id).map(|hit| hit.score);
                }
                search.top = ranking.top();
                // A well known item can lie past the first page of its group.
                if let Some(top) = &search.top
                    && let Some((_, id)) = shown.iter().find(|(_, id)| id.to_string() == top.id)
                {
                    self.put("top", vec![*id]);
                }
            }
            search.close_only = query.close.only
                && search.total > 0
                && matched_collections == 0
                && search.playlists.as_ref().is_none_or(|p| p.total == 0);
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

    #[tokio::test]
    #[ignore = "requires Docker and a disposable PostgreSQL fixture with 374,000 songs and 81,000 albums"]
    async fn guest_search_uses_music_indexes_for_a_missing_word() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("guest_search_plan").await;
        crate::db::migrate(&pool).await?;
        let library = Uuid::now_v7();
        let artist = Uuid::now_v7();
        let album = Uuid::now_v7();
        sqlx::query("INSERT INTO libraries(id,name,kind) VALUES($1,'Search plan fixture','music')")
            .bind(library)
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id)
                     VALUES ($2,$1,'artist','artist','Finch','Finch','Finch',NULL),
                            ($3,$1,'album','album','Current','Current','Current',$2)")
            .bind(library).bind(artist).bind(album).execute(&pool).await?;
        sqlx::query("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,search_terms,parent_id)
                     SELECT $1,n::text,'track',title,title,title,title||' finch current',$2
                     FROM (SELECT n,'fixture '||md5(n::text) AS title FROM generate_series(1,374000) AS n) songs")
            .bind(library).bind(album).execute(&pool).await?;
        sqlx::query("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,search_terms,parent_id)
                     SELECT $1,'album-'||n,'album',title,title,title,title||' finch',$2
                     FROM (SELECT n,'fixture album '||md5(n::text) AS title FROM generate_series(1,80999) AS n) albums")
            .bind(library).bind(artist).execute(&pool).await?;
        sqlx::query("VACUUM ANALYZE entities")
            .execute(&pool)
            .await?;
        let terms = Terms::new(&pool, "qzxwvunmatched").await.map_err(|error| {
            anyhow::anyhow!("could not fold the fixture query: {}", error.status())
        })?;
        let mut tx = matching::planned(&pool).await?;
        for (group, limit) in [(&ARTISTS, 6), (&ALBUMS, 12), (&SONGS, 75)] {
            let mut sql = QueryBuilder::new("EXPLAIN (ANALYZE, BUFFERS) WITH ");
            guest_hits(
                &mut sql,
                &Browse::default(),
                &[library],
                terms.clone(),
                group,
                limit,
            );
            let plan: Vec<String> = sql.build_query_scalar().fetch_all(&mut *tx).await?;
            let plan = plan.join("\n");
            eprintln!("{plan}");
            assert!(
                plan.contains("Bitmap Index Scan on entities_search_loose")
                    || plan.contains("Bitmap Index Scan on entities_music_words"),
                "{plan}"
            );
        }
        Ok(())
    }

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
