//! Libraries and lists of titles.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::http::client::resume_floor;

use super::{
    address,
    answer::{Answer, Refusal, id},
    item::{self, Item, Page, Parts, json},
    params::Params,
    playlists,
    session::Caller,
    trickplay,
};
use crate::{
    http::client,
    rights::{Age, age_open},
};

/// Heya's kinds that these lists have, with Jellyfin's names in lower case.
const KINDS: [(&str, &str); 7] = [
    ("movie", "movie"),
    ("series", "series"),
    ("season", "season"),
    ("episode", "episode"),
    ("artist", "musicartist"),
    ("album", "musicalbum"),
    ("track", "audio"),
];
/// An app that names no limit gets this many titles at most.
const MOST: i64 = 1_000;

#[derive(sqlx::FromRow)]
struct Library {
    id: Uuid,
    name: String,
    kind: String,
    titles: i64,
}

/// The libraries that these apps can show. Books are not among them.
async fn libraries(pool: &PgPool, caller: &Caller) -> Answer<Vec<Library>> {
    // The kept numbers are right only for an account without an age limit.
    Ok(sqlx::query_as(concat!(
        "SELECT l.id,l.name,l.kind,CASE WHEN (SELECT age_ceiling($2))=32767 THEN
                 coalesce((SELECT sum(c.items)::bigint FROM library_deltas c
                     WHERE c.measure='titles' AND c.library_id=l.id AND c.kind IN ('movie','series','album')),0)
             ELSE (SELECT count(*) FROM entities e WHERE e.library_id=l.id
                 AND e.kind IN ('movie','series','album') AND e.available",
        age_open!("e", "$2"),
        ") END AS titles
         FROM libraries l WHERE l.id=ANY($1) AND l.removed_at IS NULL
           AND l.kind IN ('movies','tv','anime','music') ORDER BY lower(l.name),l.id"
    ))
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?)
}

impl Library {
    fn collection(&self) -> &'static str {
        match self.kind.as_str() {
            "movies" => "movies",
            "music" => "music",
            _ => "tvshows",
        }
    }

    fn view(self) -> Answer<Item> {
        let collection = self.collection();
        let mut item = item::plain("CollectionFolder", id(self.id), self.name)?;
        item.sort_name = Some(item.name.to_lowercase());
        item.is_folder = true;
        item.collection_type = Some(collection);
        item.child_count = Some(self.titles);
        Ok(item)
    }
}

/// One of the libraries.
pub(super) async fn view(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Item> {
    let mut found = libraries(pool, caller).await?.into_iter();
    found
        .find(|library| library.id == id)
        .ok_or(Refusal::Missing)?
        .view()
}

pub(super) async fn views(caller: Caller, State(pool): State<PgPool>) -> Answer<Json<Value>> {
    let items = libraries(&pool, &caller).await?;
    let items: Vec<Item> = items
        .into_iter()
        .map(Library::view)
        .collect::<Answer<_>>()?;
    json(&page(items, 0))
}

pub(super) fn page<T>(items: Vec<T>, start: i64) -> Page<T> {
    Page {
        total_record_count: items.len() as i64 + start,
        start_index: start,
        items,
    }
}

pub(super) async fn grouping(caller: Caller, State(pool): State<PgPool>) -> Answer<Json<Value>> {
    let libraries = libraries(&pool, &caller).await?;
    Ok(Json(
        libraries
            .into_iter()
            .map(|l| json!({"Name": l.name, "Id": id(l.id)}))
            .collect(),
    ))
}

/// The folders of the server are not shown to an app.
pub(super) async fn folders(caller: Caller, State(pool): State<PgPool>) -> Answer<Json<Value>> {
    let libraries = libraries(&pool, &caller).await?;
    Ok(Json(
        libraries
            .into_iter()
            .map(|library| {
                let place = format!("/{}", library.name);
                json!({
                    "Name": library.name,
                    "Locations": [place],
                    "CollectionType": library.collection(),
                    "LibraryOptions": {"Enabled": true, "PathInfos": [{"Path": place}],
                        "EnableAutomaticSeriesGrouping": true, "SeasonZeroDisplayName": "Specials",
                        "TypeOptions": []},
                    "ItemId": id(library.id),
                    "PrimaryImageItemId": id(library.id),
                    "RefreshStatus": "Idle",
                })
            })
            .collect(),
    ))
}

/// How a list is ordered. Each fits an index of one library and one kind.
#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Title,
    Added,
    Released,
    Year,
    Rating,
    Critics,
    Length,
    Played,
    Plays,
    Number,
    /// Songs in the order of their albums.
    Album,
    /// Albums, or the songs on them, in the order of their artists.
    Artist,
    Random,
}

impl Sort {
    fn read(params: &Params) -> (Self, bool) {
        let down = params
            .get("sortorder")
            .is_some_and(|order| order.to_ascii_lowercase().starts_with("desc"));
        let sort = params.list("sortby").find_map(|name| {
            Some(match name.to_ascii_lowercase().as_str() {
                "sortname" | "name" | "seriessortname" => Self::Title,
                "datecreated" | "datelastcontentadded" => Self::Added,
                "premieredate" => Self::Released,
                "productionyear" => Self::Year,
                "communityrating" => Self::Rating,
                "criticrating" => Self::Critics,
                "runtime" => Self::Length,
                "dateplayed" => Self::Played,
                "playcount" => Self::Plays,
                "album" => Self::Album,
                "albumartist" | "artist" => Self::Artist,
                "parentindexnumber" | "indexnumber" | "airedepisodeorder" => Self::Number,
                "random" => Self::Random,
                _ => return None,
            })
        });
        (sort.unwrap_or(Self::Title), down)
    }

    /// The value to sort by, and whether the index has it from high to low.
    fn column(self) -> (&'static str, bool) {
        match self {
            Self::Title => ("e.sort_title", false),
            Self::Added => ("e.added_at", true),
            Self::Released => ("e.release_date", true),
            Self::Year => ("e.year", true),
            Self::Rating => ("e.audience_rating", true),
            Self::Critics => ("e.critic_rating", true),
            Self::Length => ("e.duration_ms", true),
            Self::Played => (
                "(SELECT w.last_played_at FROM account_items w
                  WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id AND w.account_id=viewer.id)",
                true,
            ),
            Self::Plays => (
                "(SELECT w.play_count FROM account_items w
                  WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id AND w.account_id=viewer.id)",
                true,
            ),
            // `Filter::page` has the order of these.
            Self::Album | Self::Artist => ("e.sort_title", false),
            Self::Number => (
                "(SELECT coalesce(ts.season_number,0)*100000+te.episode_number FROM entity_specs te
                  LEFT JOIN entity_specs ts ON ts.kind='season' AND ts.id=e.parent_id WHERE te.kind='episode' AND te.id=e.id)",
                false,
            ),
            Self::Random => ("random()", false),
        }
    }

    /// The order of the values, then of the IDs, as an index can give them.
    fn order(self, down: bool) -> (&'static str, &'static str) {
        let (_, high_first) = self.column();
        let nullable = !matches!(
            self,
            Self::Title | Self::Added | Self::Random | Self::Album | Self::Artist
        );
        // These two indexes run through the IDs downwards as well.
        let ids_down = matches!(self, Self::Released | Self::Length);
        let value = match (down, nullable) {
            (true, true) => "DESC NULLS LAST",
            (true, false) => "DESC",
            (false, true) => "ASC NULLS FIRST",
            (false, false) => "ASC",
        };
        let forward = down == high_first;
        (value, if forward == ids_down { "DESC" } else { "ASC" })
    }

    /// Only music has artists and albums, and a list of one kind. The number of
    /// a song counts within its album.
    fn of(self, kinds: &[&str]) -> Self {
        match (self, kinds) {
            (Self::Number | Self::Album, ["track"]) => Self::Album,
            (Self::Artist, ["track" | "album"]) => Self::Artist,
            (Self::Album | Self::Artist, _) => Self::Title,
            (Self::Number, ["artist" | "album"]) => Self::Title,
            (sort, _) => sort,
        }
    }
}

/// Where the titles of one library and one kind come from, the parts of their
/// order, and the condition. Songs come album by album, so that the index of
/// the albums gives their order.
fn source(sort: Sort, kind: &str) -> Option<(&'static str, &'static [&'static str], &'static str)> {
    Some(match (sort, kind) {
        (Sort::Album, "track") => (
            "entities b JOIN entities e ON e.parent_id=b.id AND e.kind='track'
             LEFT JOIN entity_specs n ON n.kind='track' AND n.id=e.id",
            &[
                "b.sort_title",
                "b.id",
                "coalesce(n.disc_number,1)",
                "coalesce(n.track_number,0)",
                "e.id",
            ],
            "b.library_id=l.id AND b.kind='album' AND b.available",
        ),
        (Sort::Artist, "track") => (
            "entities a JOIN entities b ON b.parent_id=a.id AND b.kind='album' AND b.available
             JOIN entities e ON e.parent_id=b.id AND e.kind='track'
             LEFT JOIN entity_specs n ON n.kind='track' AND n.id=e.id",
            &[
                "a.sort_title",
                "a.id",
                "b.sort_title",
                "b.id",
                "coalesce(n.disc_number,1)",
                "coalesce(n.track_number,0)",
                "e.id",
            ],
            "a.library_id=l.id AND a.kind='artist' AND a.available",
        ),
        (Sort::Artist, "album") => (
            "entities a JOIN entities e ON e.parent_id=a.id AND e.kind='album'",
            &["a.sort_title", "a.id", "e.sort_title", "e.id"],
            "a.library_id=l.id AND a.kind='artist' AND a.available",
        ),
        _ => return None,
    })
}

/// What a list has to match.
#[derive(Clone, Default)]
struct Filter {
    /// The age limit of the account.
    age: Age,
    kinds: Vec<&'static str>,
    libraries: Vec<Uuid>,
    /// Titles in this series, season, artist or album.
    within: Option<Uuid>,
    /// Artists with albums of their own.
    with_albums: bool,
    ids: Option<Vec<Uuid>>,
    without: Vec<Uuid>,
    search: Option<String>,
    starts: Option<String>,
    from: Option<String>,
    before: Option<String>,
    played: Option<bool>,
    resumable: bool,
    genres: Vec<String>,
    genre_ids: Vec<Vec<u8>>,
    studio_ids: Vec<Vec<u8>>,
    people: Vec<Uuid>,
    years: Vec<i32>,
    ratings: Vec<String>,
}

impl Filter {
    /// Whether the numbers that the database keeps for a library are enough.
    fn whole(&self) -> bool {
        self.age.max_age.is_none()
            && self.within.is_none()
            && !self.with_albums
            && self.ids.is_none()
            && self.without.is_empty()
            && self.search.is_none()
            && self.starts.is_none()
            && self.from.is_none()
            && self.before.is_none()
            && self.played.is_none()
            && !self.resumable
            && self.genres.is_empty()
            && self.genre_ids.is_empty()
            && self.studio_ids.is_empty()
            && self.people.is_empty()
            && self.years.is_empty()
            && self.ratings.is_empty()
    }

    fn write(&self, sql: &mut QueryBuilder<Postgres>) {
        sql.push(self.age.condition("e"));
        if let Some(parent) = self.within {
            sql.push(" AND (e.parent_id=").push_bind(parent);
            sql.push(
                " OR e.kind='episode' AND e.parent_id IN (
                    SELECT s.id FROM entities s WHERE s.kind='season' AND s.parent_id=",
            )
            .push_bind(parent)
            .push(
                ") OR e.kind='track' AND e.parent_id IN (
                    SELECT b.id FROM entities b WHERE b.kind='album' AND b.parent_id=",
            )
            .push_bind(parent)
            .push("))");
        }
        if self.with_albums {
            sql.push(
                " AND EXISTS (SELECT FROM entities b
                    WHERE b.parent_id=e.id AND b.kind='album' AND b.available)",
            );
        }
        if let Some(ids) = &self.ids {
            sql.push(" AND e.id=ANY(").push_bind(ids.clone()).push(")");
        }
        if !self.without.is_empty() {
            sql.push(" AND e.id NOT IN (SELECT unnest(")
                .push_bind(self.without.clone())
                .push("::uuid[]))");
        }
        if let Some(text) = &self.search {
            sql.push(" AND e.search_title LIKE '%'||heya_search_title(")
                .push_bind(text.clone())
                .push(")||'%'");
        }
        if let Some(text) = &self.starts {
            sql.push(" AND starts_with(e.sort_title,")
                .push_bind(text.clone())
                .push(")");
        }
        for (test, text) in [
            (" AND e.sort_title>=", &self.from),
            (" AND e.sort_title<", &self.before),
        ] {
            if let Some(text) = text {
                sql.push(test).push_bind(text.clone());
            }
        }
        if let Some(played) = self.played {
            sql.push(if played { " AND " } else { " AND NOT " }).push(
                "CASE WHEN e.kind IN ('series','season') THEN NOT EXISTS (
                     SELECT FROM entities x
                     LEFT JOIN account_items w ON w.position_unit IS NOT NULL AND w.entity_id=x.id AND w.account_id=viewer.id
                     WHERE x.kind='episode' AND x.available AND NOT coalesce(w.finished,false)
                       AND x.parent_id IN (SELECT e.id WHERE e.kind='season' UNION ALL
                           SELECT t.id FROM entities t WHERE t.parent_id=e.id AND t.kind='season'))
                 WHEN e.kind='track' THEN EXISTS (SELECT FROM account_items w
                     WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id AND w.account_id=viewer.id AND w.play_count>0)
                 WHEN e.kind='album' THEN EXISTS (SELECT FROM entities x
                     JOIN account_items w ON w.position_unit IS NOT NULL AND w.entity_id=x.id AND w.account_id=viewer.id
                     WHERE x.parent_id=e.id AND x.kind='track' AND x.available AND w.play_count>0)
                 ELSE EXISTS (SELECT FROM account_items w
                     WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id AND w.account_id=viewer.id AND w.finished) END",
            );
        }
        if self.resumable {
            sql.push(
                " AND EXISTS (SELECT FROM account_items w WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id
                    AND w.account_id=viewer.id AND NOT w.finished
                    AND w.position>=CASE WHEN e.kind IN ('movie','episode') THEN ",
            );
            sql.push(resume_floor!("e.duration_ms"));
            sql.push(" ELSE 1 END) AND e.kind<>'track'");
        }
        // Apps see the network of a show as its studio.
        for (keys, digest, values) in [
            ("'genre'", "genre:", &self.genre_ids),
            ("'studio','network'", "studio:", &self.studio_ids),
        ] {
            if values.is_empty() {
                continue;
            }
            sql.push(
                " AND EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key IN (",
            )
            .push(keys)
            .push(") AND substring(sha256(convert_to('")
            .push(digest)
            .push("'||lower(d.value),'UTF8')) FROM 1 FOR 16)=ANY(")
            .push_bind(values.clone())
            .push("))");
        }
        // As an array, so that the index of the values finds a rare one at once.
        for (test, values) in [
            (
                "d.key='genre' AND octet_length(d.value)<=2500 AND d.value=ANY(ARRAY(
                     SELECT unnest(ARRAY[v,heya_genre(v)]) FROM unnest(",
                &self.genres,
            ),
            (
                "d.key='content_rating' AND d.value=ANY(ARRAY(SELECT v FROM unnest(",
                &self.ratings,
            ),
        ] {
            if !values.is_empty() {
                sql.push(" AND EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id AND ")
                    .push(test)
                    .push_bind(values.clone())
                    .push(") v)))");
            }
        }
        if !self.people.is_empty() {
            sql.push(
                " AND EXISTS (SELECT FROM item_credits c WHERE c.credit_type='person' AND c.entity_id=e.id AND c.person_id=ANY(",
            )
            .push_bind(self.people.clone())
            .push("))");
        }
        if !self.years.is_empty() {
            sql.push(" AND e.year=ANY(")
                .push_bind(self.years.clone())
                .push(")");
        }
    }

    /// The IDs of one page. Each library and kind gives its own first titles in
    /// the order of an index, and those are merged.
    async fn page(
        &self,
        pool: &PgPool,
        account: Uuid,
        (sort, down): (Sort, bool),
        start: i64,
        limit: i64,
    ) -> Answer<Vec<Uuid>> {
        if self.kinds.is_empty() || self.libraries.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if let (Sort::Plays | Sort::Played, true, [kind @ ("track" | "album")]) =
            (sort, down, self.kinds.as_slice())
        {
            return self.played(pool, account, kind, sort, start, limit).await;
        }
        let (value, ids) = sort.order(down);
        if let [kind] = self.kinds.as_slice()
            && self.search.is_none()
            && let Some(source) = source(sort, kind)
        {
            let way = if down { " DESC" } else { "" };
            let (tables, order, condition) = source;
            let inner: Vec<String> = order.iter().map(|part| format!("{part}{way}")).collect();
            let mut sql = QueryBuilder::new("SELECT x.id FROM (SELECT ");
            sql.push_bind(account)
                .push("::uuid AS id) viewer CROSS JOIN unnest(")
                .push_bind(self.libraries.clone())
                .push("::uuid[]) l(id) CROSS JOIN LATERAL (SELECT e.id,ROW(")
                .push(order.join(","))
                .push(") AS value FROM ")
                .push(tables)
                .push(" WHERE ")
                .push(condition)
                .push(" AND e.library_id=l.id AND e.available");
            self.write(&mut sql);
            sql.push(" ORDER BY ")
                .push(inner.join(","))
                .push(" LIMIT ")
                .push_bind(start + limit)
                .push(") x ORDER BY x.value")
                .push(way)
                .push(" OFFSET ")
                .push_bind(start)
                .push(" LIMIT ")
                .push_bind(limit);
            return Ok(sql.build_query_scalar().fetch_all(pool).await?);
        }
        let kinds: Vec<String> = self.kinds.iter().map(|kind| (*kind).to_owned()).collect();
        let mut sql = QueryBuilder::new("SELECT x.id FROM (SELECT ");
        sql.push_bind(account)
            .push("::uuid AS id) viewer CROSS JOIN ");
        if self.search.is_some() {
            // The index of the words finds few titles, so those are sorted.
            sql.push("LATERAL (SELECT e.id,")
                .push(sort.column().0)
                .push(" AS value FROM entities e WHERE e.library_id=ANY(")
                .push_bind(self.libraries.clone())
                .push(") AND e.kind=ANY(")
                .push_bind(kinds)
                .push(") AND e.available");
            self.write(&mut sql);
        } else {
            sql.push("unnest(")
                .push_bind(self.libraries.clone())
                .push("::uuid[]) l(id) CROSS JOIN unnest(")
                .push_bind(kinds)
                .push("::text[]) k(kind) CROSS JOIN LATERAL (SELECT e.id,")
                .push(sort.column().0)
                .push(" AS value FROM entities e WHERE e.library_id=l.id AND e.kind=k.kind AND e.available");
            self.write(&mut sql);
            sql.push(" ORDER BY ")
                .push(sort.column().0)
                .push(" ")
                .push(value);
            sql.push(",e.id ")
                .push(ids)
                .push(" LIMIT ")
                .push_bind(start + limit);
        }
        sql.push(") x ORDER BY x.value ")
            .push(value)
            .push(",x.id ")
            .push(ids);
        sql.push(" OFFSET ")
            .push_bind(start)
            .push(" LIMIT ")
            .push_bind(limit);
        Ok(sql.build_query_scalar().fetch_all(pool).await?)
    }

    /// Songs or albums that were played, the last or the most played one first,
    /// and then all others by their name. An account has played few of them.
    async fn played(
        &self,
        pool: &PgPool,
        account: Uuid,
        kind: &str,
        sort: Sort,
        start: i64,
        limit: i64,
    ) -> Answer<Vec<Uuid>> {
        let mut sql = QueryBuilder::new("SELECT e.id FROM (SELECT ");
        sql.push(if kind == "album" {
            "t.parent_id"
        } else {
            "t.id"
        })
        .push(
            " AS id,sum(w.play_count) AS plays,max(w.last_played_at) AS played
                 FROM account_items w JOIN entities t ON w.position_unit IS NOT NULL AND t.id=w.entity_id AND t.kind='track'
                 WHERE w.play_count>0 AND w.account_id=",
        )
        .push_bind(account)
        .push(" GROUP BY 1) v JOIN entities e ON e.id=v.id AND e.available AND e.kind=")
        .push_bind(kind.to_owned())
        .push(" AND e.library_id=ANY(")
        .push_bind(self.libraries.clone())
        .push(") CROSS JOIN (SELECT ")
        .push_bind(account)
        .push("::uuid AS id) viewer WHERE true");
        self.write(&mut sql);
        sql.push(if sort == Sort::Plays {
            " ORDER BY v.plays DESC,v.played DESC NULLS LAST,e.id"
        } else {
            " ORDER BY v.played DESC NULLS LAST,e.id"
        });
        let played: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
        let known = played.len() as i64;
        let mut found: Vec<Uuid> = played
            .iter()
            .copied()
            .skip(start as usize)
            .take(limit as usize)
            .collect();
        let missing = limit - found.len() as i64;
        if missing > 0 && self.played != Some(true) {
            let rest = Self {
                without: [self.without.as_slice(), &played].concat(),
                ..self.clone()
            };
            let by_name = (Sort::Title, false);
            // The others have one order that this function is not part of.
            let page = rest.page(pool, account, by_name, (start - known).max(0), missing);
            found.extend(Box::pin(page).await?);
        }
        Ok(found)
    }

    async fn total(&self, pool: &PgPool, account: Uuid) -> Answer<i64> {
        if self.kinds.is_empty() || self.libraries.is_empty() {
            return Ok(0);
        }
        let kinds: Vec<String> = self.kinds.iter().map(|kind| (*kind).to_owned()).collect();
        if self.whole() {
            return Ok(sqlx::query_scalar(
                "SELECT coalesce(sum(items),0)::bigint FROM library_deltas
                 WHERE measure='titles' AND library_id=ANY($1) AND kind=ANY($2)",
            )
            .bind(&self.libraries)
            .bind(kinds)
            .fetch_one(pool)
            .await?);
        }
        let mut sql = QueryBuilder::new("SELECT count(*) FROM entities e CROSS JOIN (SELECT ");
        sql.push_bind(account)
            .push("::uuid AS id) viewer WHERE e.library_id=ANY(");
        sql.push_bind(self.libraries.clone())
            .push(") AND e.kind=ANY(");
        sql.push_bind(kinds).push(") AND e.available");
        self.write(&mut sql);
        Ok(sql.build_query_scalar().fetch_one(pool).await?)
    }
}

fn number(params: &Params, name: &'static str) -> Answer<Option<i64>> {
    params
        .get(name)
        .map(|text| {
            text.parse()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or(Refusal::Invalid(name))
        })
        .transpose()
}

/// The first title and the number of titles of a page.
pub(super) fn window(params: &Params) -> Answer<(i64, i64)> {
    let start = number(params, "startindex")?.unwrap_or(0).min(10_000_000);
    Ok((start, number(params, "limit")?.unwrap_or(MOST).min(MOST)))
}

fn digests(params: &Params, name: &'static str) -> Answer<Vec<Vec<u8>>> {
    params
        .ids(name)
        .map(|found| found.map(|id| id.as_bytes().to_vec()))
        .collect()
}

/// Whether the app asks for the files of each title. They cost more to read.
pub(super) fn parts(params: &Params) -> Parts {
    let files = params.list("fields").any(|field| {
        ["mediasources", "mediastreams", "path"].contains(&field.to_ascii_lowercase().as_str())
    });
    if files { Parts::Files } else { Parts::Card }
}

/// The account's own list, and the music that it loves. Apps show both as its
/// favourites.
pub(super) async fn saved(pool: &PgPool, account: Uuid) -> Answer<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT m.entity_id FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
         WHERE l.account_id=$1 AND l.type IN ('saved','loved')",
    )
    .bind(account)
    .fetch_all(pool)
    .await?)
}

/// What a parent is: one of the libraries, or a title with others in it.
pub(super) enum Parent {
    Library(Uuid),
    Series(Uuid),
    Season(Uuid),
    Artist(Uuid),
    Album(Uuid),
}

pub(super) async fn parent(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<Parent> {
    if caller.rights.libraries.contains(&id) {
        return Ok(Parent::Library(id));
    }
    let kind: Option<String> = sqlx::query_scalar(concat!(
        "SELECT e.kind FROM entities e WHERE e.id=$1 AND e.library_id=ANY($2) AND e.available",
        age_open!("e", "$3")
    ))
    .bind(id)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_optional(pool)
    .await?;
    match kind.as_deref() {
        Some("series") => Ok(Parent::Series(id)),
        Some("season") => Ok(Parent::Season(id)),
        Some("artist") => Ok(Parent::Artist(id)),
        Some("album") => Ok(Parent::Album(id)),
        _ => Err(Refusal::Missing),
    }
}

pub(super) async fn is_music(pool: &PgPool, library: Uuid) -> Answer<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM libraries WHERE id=$1 AND kind='music')")
            .bind(library)
            .fetch_one(pool)
            .await?,
    )
}

/// The names behind the IDs of genres. Music has too many songs to make the ID
/// of each genre of each song.
async fn genre_names(pool: &PgPool, libraries: &[Uuid], wanted: &[Vec<u8>]) -> Answer<Vec<String>> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT genre FROM library_deltas WHERE measure='genre' AND library_id=ANY($1)",
    )
    .bind(libraries)
    .fetch_all(pool)
    .await?;
    Ok(names
        .into_iter()
        .filter(|name| {
            let own = item::named("genre", name.clone()).id;
            wanted.iter().any(|wanted| hex::encode(wanted) == own)
        })
        .collect())
}

/// The albums and songs of these artists. `own` leaves out what an artist only
/// plays on, and `guest` what is on an album of the artist.
async fn by_artists(
    pool: &PgPool,
    caller: &Caller,
    artists: &[Uuid],
    (own, guest): (bool, bool),
) -> Answer<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "WITH own AS MATERIALIZED (
             SELECT id FROM entities WHERE $3 AND parent_id=ANY($1) AND kind='album'
         ), guest AS MATERIALIZED (
             SELECT e.id,e.parent_id FROM item_credits c JOIN entities e ON c.credit_type='artist' AND e.id=c.entity_id
             JOIN entities b ON b.id=e.parent_id
             WHERE $4 AND c.artist_id=ANY($1) AND c.role='performer' AND e.kind='track'
               AND e.available AND e.library_id=ANY($2) AND ($3 OR b.parent_id<>ALL($1))
         ) SELECT id FROM own
           UNION SELECT t.id FROM entities t WHERE t.parent_id IN (SELECT id FROM own) AND t.kind='track'
           UNION SELECT id FROM guest UNION SELECT parent_id FROM guest",
    )
    .bind(artists)
    .bind(&caller.rights.libraries)
    .bind(own)
    .bind(guest)
    .fetch_all(pool)
    .await?)
}

/// Only these titles, among those that the filter has already.
fn narrow(ids: &mut Option<Vec<Uuid>>, found: Vec<Uuid>) {
    *ids = Some(match ids.take() {
        Some(ids) => {
            let found: std::collections::HashSet<Uuid> = found.into_iter().collect();
            ids.into_iter().filter(|id| found.contains(id)).collect()
        }
        None => found,
    });
}

pub(super) async fn items(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    let recursive = params.is("recursive");
    let ids: Vec<Uuid> = params.ids("ids").collect::<Answer<_>>()?;
    let wanted: Vec<String> = params
        .list("includeitemtypes")
        .map(str::to_ascii_lowercase)
        .collect();
    let search = params.get("searchterm").map(str::to_owned);
    if wanted == ["playlist"] {
        return playlists::all(&pool, &caller, &params).await;
    }
    let root = params.id("parentid")?;
    if root.is_none() && !recursive && ids.is_empty() && search.is_none() && wanted.is_empty() {
        return views(caller, State(pool)).await;
    }
    let mut filter = Filter {
        age: caller.rights.age,
        libraries: caller.rights.libraries.clone(),
        without: params.ids("excludeitemids").collect::<Answer<_>>()?,
        starts: params.get("namestartswith").map(str::to_lowercase),
        from: params.get("namestartswithorgreater").map(str::to_lowercase),
        before: params.get("namelessthan").map(str::to_lowercase),
        genres: params.piped("genres"),
        with_albums: params.is("hasalbums"),
        studio_ids: digests(&params, "studioids")?,
        ratings: params.piped("officialratings"),
        people: params.ids("personids").collect::<Answer<_>>()?,
        years: params
            .list("years")
            .filter_map(|year| year.parse().ok())
            .collect(),
        search,
        ..Default::default()
    };
    let media: Vec<String> = params
        .list("mediatypes")
        .map(str::to_ascii_lowercase)
        .collect();
    let sound = media.iter().any(|kind| kind == "audio");
    let mut usual: &[&str] = &["movie", "series"];
    let mut music = false;
    match root {
        None => {}
        Some(root) => match parent(&pool, &caller, root).await {
            Err(Refusal::Missing) => {
                let list = playlists::find(&pool, &caller, root).await?;
                let list = list.ok_or(Refusal::Missing)?;
                return playlists::inside(&pool, &caller, &list, &params).await;
            }
            Err(other) => return Err(other),
            Ok(Parent::Library(library)) => {
                filter.libraries = vec![library];
                music = is_music(&pool, library).await?;
                if music {
                    usual = &["artist"];
                }
            }
            Ok(Parent::Artist(artist)) => {
                filter.within = Some(artist);
                music = true;
                usual = &["album"];
            }
            Ok(Parent::Album(album)) => {
                filter.within = Some(album);
                music = true;
                usual = &["track"];
            }
            Ok(Parent::Series(series)) => {
                filter.within = Some(series);
                usual = &["season"];
            }
            Ok(Parent::Season(season)) => {
                filter.within = Some(season);
                usual = &["episode"];
            }
        },
    }
    // Music is only among the titles where an app asks for it. Those for films
    // do not know what to do with a song.
    if !ids.is_empty() {
        usual = &[
            "movie", "series", "season", "episode", "artist", "album", "track",
        ];
    } else if recursive {
        usual = match filter.within {
            _ if music => &["artist", "album", "track"],
            Some(_) => &["season", "episode"],
            None if sound => &["track"],
            None => &["movie", "series", "season", "episode"],
        };
    }
    let genres = digests(&params, "genreids")?;
    let names = genre_names(&pool, &filter.libraries, &genres).await?;
    if filter.genres.is_empty() && !names.is_empty() {
        filter.genres = names;
    } else {
        filter.genre_ids = genres;
    }
    if !ids.is_empty() {
        filter.ids = Some(ids.clone());
    }
    let without: Vec<String> = params
        .list("excludeitemtypes")
        .map(str::to_ascii_lowercase)
        .collect();
    filter.kinds = KINDS
        .into_iter()
        .filter(|(kind, name)| {
            let asked = match wanted.is_empty() {
                true => usual.contains(kind),
                false => wanted.iter().any(|wanted| wanted == name),
            };
            let media = media.is_empty()
                || sound && *kind == "track"
                || media.iter().any(|m| m == "video") && matches!(*kind, "movie" | "episode");
            asked && media && !without.iter().any(|without| without == name)
        })
        .map(|(kind, _)| kind)
        .collect();
    // An app names artists and albums by these.
    for (name, which) in [
        ("artistids", (true, true)),
        ("albumartistids", (true, false)),
        ("contributingartistids", (false, true)),
    ] {
        let artists: Vec<Uuid> = params.ids(name).collect::<Answer<_>>()?;
        if !artists.is_empty() {
            let found = by_artists(&pool, &caller, &artists, which).await?;
            narrow(&mut filter.ids, found);
        }
    }
    let albums: Vec<Uuid> = params.ids("albumids").collect::<Answer<_>>()?;
    if !albums.is_empty() {
        let found = sqlx::query_scalar(
            "SELECT id FROM entities WHERE parent_id=ANY($1) AND kind='track' AND available",
        )
        .bind(albums)
        .fetch_all(&pool)
        .await?;
        narrow(&mut filter.ids, found);
    }
    filter.played = params.flag("isplayed");
    let mut favorite = params.flag("isfavorite");
    for name in params.list("filters") {
        match name.to_ascii_lowercase().as_str() {
            "isplayed" => filter.played = Some(true),
            "isunplayed" => filter.played = Some(false),
            "isresumable" => filter.resumable = true,
            "isfolder" => filter
                .kinds
                .retain(|kind| matches!(*kind, "series" | "season" | "artist" | "album")),
            "isnotfolder" => filter
                .kinds
                .retain(|kind| matches!(*kind, "movie" | "episode" | "track")),
            "isfavorite" | "isfavoriteorlikes" => favorite = Some(true),
            // Heya keeps no thumbs for films and shows, so none match.
            "likes" | "dislikes" => filter.kinds.clear(),
            _ => {}
        }
    }
    if params.is("ismissing") {
        filter.kinds.clear();
    }
    if let Some(favorite) = favorite {
        let saved = saved(&pool, caller.rights.account).await?;
        if favorite {
            narrow(&mut filter.ids, saved);
        } else {
            filter.without.extend(saved);
        }
    }
    let (sort, down) = Sort::read(&params);
    // An album has its songs in its own order.
    let sort = match (&params.get("sortby"), filter.kinds.as_slice()) {
        (None, ["track"]) if filter.within.is_some() => Sort::Album,
        _ => sort.of(&filter.kinds),
    };
    let account = caller.rights.account;
    let total = async {
        match params.get("enabletotalrecordcount") {
            Some(value) if value.eq_ignore_ascii_case("false") => Ok(None),
            _ => filter.total(&pool, account).await.map(Some),
        }
    };
    let found = async {
        let found = filter
            .page(&pool, account, (sort, down), start, limit)
            .await?;
        // Apps ask so for what they are about to play. In a long list it would
        // open a file for each title.
        let sheets = (1..=trickplay::MOST).contains(&ids.len())
            && params
                .list("fields")
                .any(|field| field.eq_ignore_ascii_case("trickplay"));
        let parts = if sheets { Parts::Files } else { parts(&params) };
        let mut items = item::read(&pool, &caller, &found, parts).await?;
        if sheets {
            trickplay::add(&pool, &mut items).await;
        }
        Ok(items)
    };
    let (total, mut items) = tokio::try_join!(total, found)?;
    // Titles that are named come in the order of their names.
    if params.get("sortby").is_none() && !ids.is_empty() {
        let place: HashMap<String, usize> = ids
            .into_iter()
            .enumerate()
            .map(|(n, own)| (id(own), n))
            .collect();
        items.sort_by_key(|item| place.get(&item.id).copied());
    }
    json(&Page {
        total_record_count: total.unwrap_or(start + items.len() as i64),
        start_index: start,
        items,
    })
}

/// New films and the shows that got new episodes, without what was watched.
pub(super) async fn latest(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let limit = number(&params, "limit")?.unwrap_or(20).min(200);
    let libraries = match params.id("parentid")? {
        None => caller.rights.libraries.clone(),
        Some(id) => match parent(&pool, &caller, id).await? {
            Parent::Library(id) if is_music(&pool, id).await? => {
                let found: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM entities WHERE library_id=$1 AND kind='album' AND available
                     ORDER BY added_at DESC,id LIMIT $2",
                )
                .bind(id)
                .bind(limit)
                .fetch_all(&pool)
                .await?;
                return json(&item::read(&pool, &caller, &found, parts(&params)).await?);
            }
            Parent::Library(id) => vec![id],
            _ => return Ok(Json(json!([]))),
        },
    };
    let wanted: Vec<String> = params
        .list("includeitemtypes")
        .map(str::to_ascii_lowercase)
        .collect();
    let wants =
        |names: &[&str]| wanted.is_empty() || wanted.iter().any(|w| names.contains(&w.as_str()));
    let watched = params
        .get("isplayed")
        .map(|value| value.eq_ignore_ascii_case("true"));
    let found: Vec<Uuid> = sqlx::query_scalar(concat!(
        "WITH films AS (
             SELECT x.id,x.added_at FROM unnest($1::uuid[]) l(id) CROSS JOIN LATERAL (
                 SELECT e.id,e.added_at FROM entities e
                 WHERE $4 AND e.library_id=l.id AND e.kind='movie' AND e.available
                   AND coalesce((SELECT w.finished FROM account_items w
                       WHERE w.position_unit IS NOT NULL AND w.entity_id=e.id AND w.account_id=$2),false)=coalesce($6,false)",
        age_open!("e", "$2"),
        " ORDER BY e.added_at DESC,e.id LIMIT $3) x
         ), arrivals AS (
             SELECT x.parent_id,x.added_at FROM unnest($1::uuid[]) l(id) CROSS JOIN LATERAL (
                 SELECT e.id,e.parent_id,e.added_at FROM entities e
                 WHERE $5 AND e.library_id=l.id AND e.kind='episode' AND e.available",
        age_open!("e", "$2"),
        " ORDER BY e.added_at DESC,e.id LIMIT 5000) x
             WHERE coalesce((SELECT w.finished FROM account_items w
                 WHERE w.position_unit IS NOT NULL AND w.entity_id=x.id AND w.account_id=$2),false)=coalesce($6,false)
         ), shows AS (
             SELECT s.parent_id AS id,max(a.added_at) AS added_at
             FROM arrivals a JOIN entities s ON s.id=a.parent_id GROUP BY s.parent_id
         ) SELECT id FROM (SELECT * FROM films UNION ALL SELECT * FROM shows) found
           ORDER BY added_at DESC,id LIMIT $3"
    ))
    .bind(libraries)
    .bind(caller.rights.account)
    .bind(limit)
    .bind(wants(&["movie", "video"]))
    .bind(wants(&["series", "season", "episode"]))
    .bind(watched)
    .fetch_all(&pool)
    .await?;
    json(&item::read(&pool, &caller, &found, parts(&params)).await?)
}

/// Films and episodes that were started, the last one first.
pub(super) async fn resume(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    let media: Vec<String> = params
        .list("mediatypes")
        .map(str::to_ascii_lowercase)
        .collect();
    if !media.is_empty() && !media.iter().any(|kind| kind == "video") {
        return json(&page(Vec::<Item>::new(), start));
    }
    let mut libraries = caller.rights.libraries.clone();
    if let Some(id) = params.id("parentid")? {
        match parent(&pool, &caller, id).await? {
            Parent::Library(id) => libraries = vec![id],
            _ => libraries.clear(),
        }
    }
    let found: Vec<(Uuid, i64)> = sqlx::query_as(concat!(
        "SELECT e.id,count(*) OVER () FROM account_items w JOIN entities e ON w.position_unit IS NOT NULL AND e.id=w.entity_id
         WHERE w.account_id=$1 AND NOT w.continue_hidden AND NOT w.finished
           AND w.last_played_at IS NOT NULL AND w.position_unit='ms' AND w.position>=",
        resume_floor!("e.duration_ms"),
        "
           AND e.available AND e.kind IN ('movie','episode') AND e.library_id=ANY($2)",
        age_open!("e", "$1"),
        " ORDER BY w.last_played_at DESC,e.id OFFSET $3 LIMIT $4"
    ))
    .bind(caller.rights.account)
    .bind(libraries)
    .bind(start)
    .bind(limit)
    .fetch_all(&pool)
    .await?;
    let total = found.first().map_or(start, |(_, total)| *total);
    let ids: Vec<Uuid> = found.into_iter().map(|(id, _)| id).collect();
    json(&Page {
        items: item::read(&pool, &caller, &ids, parts(&params)).await?,
        total_record_count: total,
        start_index: start,
    })
}

/// The episode to watch next in each show, by Heya's own rule.
pub(super) async fn next_up(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    let mut libraries = caller.rights.libraries.clone();
    if let Some(id) = params.id("parentid")? {
        match parent(&pool, &caller, id).await? {
            Parent::Library(id) => libraries = vec![id],
            _ => libraries.clear(),
        }
    }
    let one = params.id("seriesid")?;
    // Apps show the begun episodes in a list of their own, and not all of them
    // say so. The page of one show has no such list.
    let unbegun = match params.get("enableresumable") {
        Some(value) => value.eq_ignore_ascii_case("false"),
        None => one.is_none(),
    };
    // One show, and shows without a begun episode, are looked for among all.
    let (offset, take) = if one.is_some() || unbegun {
        (0, MOST)
    } else {
        (start, limit)
    };
    let (mut ids, mut total) =
        client::next_episodes(&pool, caller.rights.account, &libraries, offset, take).await?;
    if unbegun {
        let begun: Vec<Uuid> = sqlx::query_scalar(concat!(
            "SELECT w.entity_id FROM account_items w JOIN entities e ON w.position_unit IS NOT NULL AND e.id=w.entity_id
             WHERE w.account_id=$1 AND w.entity_id=ANY($2) AND NOT w.finished
               AND w.position_unit='ms' AND w.position>=",
            resume_floor!("e.duration_ms"),
        ))
        .bind(caller.rights.account)
        .bind(&ids)
        .fetch_all(&pool)
        .await?;
        ids.retain(|id| !begun.contains(id));
        total = ids.len() as i64;
        if one.is_none() {
            ids = ids
                .into_iter()
                .skip(start as usize)
                .take(limit as usize)
                .collect();
        }
    }
    let mut items = item::read(&pool, &caller, &ids, parts(&params)).await?;
    if let Some(series) = one {
        let series = id(series);
        items.retain(|item| item.series_id.as_ref() == Some(&series));
        total = items.len() as i64;
    }
    json(&Page {
        items,
        total_record_count: total,
        start_index: start,
    })
}

/// A path has the title as `item`, whatever else is in it.
pub(super) type Names = Path<HashMap<String, String>>;

pub(super) fn named(names: &Names, name: &'static str) -> Answer<Uuid> {
    let text = names.get(name).map(String::as_str).unwrap_or_default();
    Uuid::parse_str(text).map_err(|_| Refusal::Invalid(name))
}

pub(super) async fn seasons(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let series = named(&names, "item")?;
    let Parent::Series(series) = parent(&pool, &caller, series).await? else {
        return Err(Refusal::Missing);
    };
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM entities e JOIN entity_specs t ON t.kind='season' AND t.id=e.id
         WHERE e.parent_id=$1 AND e.kind='season' AND e.available
           AND ($2::boolean IS NULL OR (t.season_number=0)=$2)
         ORDER BY t.season_number,e.id",
    )
    .bind(series)
    .bind(
        params
            .get("isspecialseason")
            .map(|v| v.eq_ignore_ascii_case("true")),
    )
    .fetch_all(&pool)
    .await?;
    json(&page(
        item::read(&pool, &caller, &found, parts(&params)).await?,
        0,
    ))
}

pub(super) async fn episodes(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    let Parent::Series(series) = parent(&pool, &caller, named(&names, "item")?).await? else {
        return Err(Refusal::Missing);
    };
    let mut found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM entities s JOIN entity_specs t ON t.kind='season' AND t.id=s.id
         JOIN entities e ON e.parent_id=s.id AND e.kind='episode' AND e.available
         JOIN entity_specs n ON n.kind='episode' AND n.id=e.id
         WHERE s.parent_id=$1 AND s.kind='season' AND s.available
           AND ($2::uuid IS NULL OR s.id=$2) AND ($3::bigint IS NULL OR t.season_number=$3)
         ORDER BY t.season_number=0,t.season_number,n.episode_number,e.id",
    )
    .bind(series)
    .bind(params.id("seasonid")?)
    .bind(number(&params, "season")?)
    .fetch_all(&pool)
    .await?;
    if let Some(own) = params.id("adjacentto")? {
        let at = found
            .iter()
            .position(|id| *id == own)
            .ok_or(Refusal::Missing)?;
        found = found[at.saturating_sub(1)..(at + 2).min(found.len())].to_vec();
    }
    if let Some(first) = params.id("startitemid")? {
        let at = found
            .iter()
            .position(|id| *id == first)
            .ok_or(Refusal::Missing)?;
        found.drain(..at);
    }
    let total = found.len() as i64;
    let ids: Vec<Uuid> = found
        .into_iter()
        .skip(start as usize)
        .take(limit as usize)
        .collect();
    json(&Page {
        items: item::read(&pool, &caller, &ids, parts(&params)).await?,
        total_record_count: total,
        start_index: start,
    })
}

fn person(
    codes: &address::Pictures,
    id_: Uuid,
    name: String,
    photo: Option<String>,
) -> Answer<Item> {
    let mut item = item::plain("Person", id(id_), name)?;
    if let Some(tag) = photo.and_then(|photo| item::portrait_tag(codes, id_, &photo)) {
        item.image_tags.insert("Primary", tag);
    }
    Ok(item)
}

/// People with a part in a title that the account can open.
pub(super) async fn persons(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    // The index of the names comes first, and a part in a title is looked up
    // only for the people that it finds.
    let sql = match params.get("searchterm") {
        Some(_) => concat!(
            "WITH hits AS MATERIALIZED (SELECT id,name,photo FROM people
                 WHERE search_name LIKE '%'||heya_search_title($1)||'%')
             SELECT p.id,p.name,p.photo FROM hits p CROSS JOIN LATERAL (
                 SELECT FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id
                 WHERE c.person_id=p.id AND e.available AND e.kind IN ('movie','series')
                   AND e.library_id=ANY($2)",
            age_open!("e", "$5"),
            " LIMIT 1) part
             ORDER BY lower(p.name),p.id OFFSET $3 LIMIT $4"
        ),
        None => concat!(
            "SELECT p.id,p.name,p.photo FROM people p
             WHERE $1::text IS NULL AND EXISTS (
                 SELECT FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id
                 WHERE c.person_id=p.id AND e.available AND e.kind IN ('movie','series')
                   AND e.library_id=ANY($2)",
            age_open!("e", "$5"),
            ")
             ORDER BY lower(p.name),p.id OFFSET $3 LIMIT $4"
        ),
    };
    let found: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(sql)
        .bind(params.get("searchterm"))
        .bind(&caller.rights.libraries)
        .bind(start)
        .bind(limit.min(200))
        .bind(caller.rights.account)
        .fetch_all(&pool)
        .await?;
    let codes = address::Pictures::of(caller.session)?;
    let items = found
        .into_iter()
        .map(|(id, name, photo)| person(&codes, id, name, photo))
        .collect::<Answer<Vec<Item>>>()?;
    json(&page(items, start))
}

pub(super) async fn one(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let wanted = named(&names, "item")?;
    if caller.rights.libraries.contains(&wanted) {
        return json(&view(&pool, &caller, wanted).await?);
    }
    match item::one(&pool, &caller, wanted).await {
        Err(Refusal::Missing) => {}
        found => {
            let mut found = [found?];
            trickplay::add(&pool, &mut found).await;
            return json(&found[0]);
        }
    }
    if let Some(list) = playlists::find(&pool, &caller, wanted).await? {
        return json(&playlists::item(&pool, &caller, list).await?);
    }
    let found: Option<(String, Option<String>)> = sqlx::query_as(concat!(
        "SELECT p.name,p.photo FROM people p WHERE p.id=$1
           AND EXISTS (SELECT FROM item_credits c JOIN entities e ON c.credit_type='person' AND e.id=c.entity_id
               WHERE c.person_id=p.id AND e.available AND e.library_id=ANY($2)",
        age_open!("e", "$3"),
        ")"
    ))
    .bind(wanted)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_optional(&pool)
    .await?;
    if let Some((name, photo)) = found {
        let codes = address::Pictures::of(caller.session)?;
        return json(&person(&codes, wanted, name, photo)?);
    }
    // Some apps look up a version before they play it. They get its title, which
    // is what every other request then names.
    let (title, _) = super::media::version(&pool, &caller, wanted)
        .await?
        .ok_or(Refusal::Missing)?;
    json(&item::one(&pool, &caller, title).await?)
}

/// Extras and trailers are not offered yet, so a title has none.
pub(super) async fn no_extras(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    exists(&pool, &caller, named(&names, "item")?).await?;
    Ok(Json(json!([])))
}

/// Nothing plays before a title.
pub(super) async fn no_intros(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    exists(&pool, &caller, named(&names, "item")?).await?;
    json(&page(Vec::<Item>::new(), 0))
}

/// The further parts of a title that lies in several files. Heya plays the first
/// part only, so it says that it cannot when there are more.
pub(super) async fn further_parts(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let id = named(&names, "item")?;
    exists(&pool, &caller, id).await?;
    let more: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entity_files WHERE entity_id=$1 AND part_number>1)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    if more {
        return Err(Refusal::Unsupported);
    }
    json(&page(Vec::<Item>::new(), 0))
}

pub(super) async fn exists(pool: &PgPool, caller: &Caller, id: Uuid) -> Answer<()> {
    let found: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS(SELECT FROM entities e WHERE e.id=$1 AND e.library_id=ANY($2)
             AND e.available",
        age_open!("e", "$3"),
        ")"
    ))
    .bind(id)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_one(pool)
    .await?;
    if found { Ok(()) } else { Err(Refusal::Missing) }
}

/// Parts of a title that an app can offer to skip.
pub(super) async fn segments(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    exists(&pool, &caller, own).await?;
    // The times are those of one file: the one that an app plays when it names
    // none.
    let file = match super::media::best(&pool, &caller, own).await {
        Ok(file) => Some(file),
        Err(Refusal::Missing) => None,
        Err(error) => return Err(error),
    };
    let found: Vec<(Uuid, String, i64, i64)> = sqlx::query_as(
        "SELECT s.id,s.kind,s.start_ms,s.end_ms FROM segments s
         WHERE s.owner='file' AND s.kind IN ('intro','credits','recap','preview') AND s.end_ms>s.start_ms
           AND s.file_id=$1
         ORDER BY s.start_ms",
    )
    .bind(file)
    .fetch_all(&pool)
    .await?;
    let items: Vec<Value> = found
        .into_iter()
        .map(|(segment, kind, start, end)| {
            json!({
                "Id": id(segment),
                "ItemId": id(own),
                "Type": match kind.as_str() {
                    "intro" => "Intro",
                    "credits" => "Outro",
                    "recap" => "Recap",
                    _ => "Preview",
                },
                "StartTicks": start * 10_000,
                "EndTicks": end * 10_000,
            })
        })
        .collect();
    json(&page(items, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_follows_an_index_in_both_directions() {
        assert_eq!(Sort::Title.order(false), ("ASC", "ASC"));
        assert_eq!(Sort::Title.order(true), ("DESC", "DESC"));
        assert_eq!(Sort::Added.order(true), ("DESC", "ASC"));
        assert_eq!(Sort::Added.order(false), ("ASC", "DESC"));
        assert_eq!(Sort::Released.order(true), ("DESC NULLS LAST", "DESC"));
        assert_eq!(Sort::Year.order(false), ("ASC NULLS FIRST", "DESC"));
    }

    #[test]
    fn the_first_known_order_is_used() {
        let params = Params::read("sortBy=IsFolder,SortName&sortOrder=Descending");
        assert!(Sort::read(&params) == (Sort::Title, true));
    }

    #[test]
    fn only_lists_of_music_are_in_the_order_of_albums() {
        assert!(Sort::Album.of(&["track"]) == Sort::Album);
        assert!(Sort::Number.of(&["track"]) == Sort::Album);
        assert!(Sort::Artist.of(&["album"]) == Sort::Artist);
        assert!(Sort::Album.of(&["album"]) == Sort::Title);
        assert!(Sort::Number.of(&["episode"]) == Sort::Number);
    }

    #[test]
    fn a_page_has_a_limit() {
        assert_eq!(
            window(&Params::read("limit=99999&startIndex=5")).unwrap(),
            (5, MOST)
        );
        assert!(window(&Params::read("limit=-1")).is_err());
    }
}
