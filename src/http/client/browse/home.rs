//! Home uses the account's row preferences and the grant-filtered, hydrated shelves.
use super::*;
use crate::http::say::Say;
use std::collections::HashMap;

pub async fn banner_choice(pool: &PgPool, user: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM config WHERE account_id=$1 AND key='home_banner'")
        .bind(user)
        .fetch_optional(pool)
        .await
}

/// Whether a part of Home shows films and shows alone. The copies in music are
/// many, and such a part need not read them.
pub async fn only_video(pool: &PgPool, user: Uuid, part: Option<&str>) -> sqlx::Result<bool> {
    Ok(match part {
        Some("watching" | "for-you" | "top-rated" | "movies" | "series" | "anime") => true,
        Some("banner") => banner_choice(pool, user).await?.as_deref() != Some("music"),
        _ => false,
    })
}

/// The candidates for the banner in order, by the account's choice.
pub async fn banner(
    pool: &PgPool,
    user: Uuid,
    shelves: &BTreeMap<String, Vec<Uuid>>,
) -> sqlx::Result<Vec<Uuid>> {
    let choice = banner_choice(pool, user).await?;
    let shelf = |key: &str| shelves.get(key).map(Vec::as_slice).unwrap_or_default();
    Ok(match choice.as_deref() {
        Some("off") => Vec::new(),
        Some("for-you") => shelf("for_you").to_vec(),
        Some("new") => {
            let rows = [shelf("movie"), shelf("tv"), shelf("anime")];
            (0..rows.iter().map(|row| row.len()).max().unwrap_or_default())
                .flat_map(|i| rows.iter().filter_map(move |row| row.get(i).copied()))
                .collect()
        }
        _ => [shelf("continuing"), shelf("playable")].concat(),
    })
}

/// How many titles the banner shows, how many of them should have a trailer,
/// and from how many good ones they are taken.
const TITLES: usize = 5;
const WITH_TRAILER: usize = 2;
pub(super) const CANDIDATES: usize = 12;

/// A title that the banner can show.
#[derive(Clone)]
pub struct Title {
    pub id: Uuid,
    pub kind: String,
    /// The account is in the middle of it, so it keeps its place.
    pub watching: bool,
    pub trailer: bool,
}

/// The first titles, with at least two that have a trailer if the next ones
/// offer them. A title gives way only if its kind stays in the banner. The two
/// that the account watched last always stay, and the other watched ones give
/// way only to watched ones. A trailer also comes first, unless that would push
/// back what the account watches.
fn with_trailers(candidates: &[Title]) -> Vec<Uuid> {
    let mut chosen: Vec<&Title> = candidates.iter().take(TITLES).collect();
    for later in candidates.iter().skip(TITLES).filter(|t| t.trailer) {
        if chosen.iter().filter(|t| t.trailer).count() >= WITH_TRAILER {
            break;
        }
        let gives_way = |at: usize| {
            let title = chosen[at];
            let last_watched = chosen[..at].iter().filter(|t| t.watching).count() < 2;
            let kind_stays = title.kind == later.kind
                || chosen.iter().filter(|t| t.kind == title.kind).count() > 1;
            !title.trailer && kind_stays && (!title.watching || later.watching && !last_watched)
        };
        if let Some(at) = (0..chosen.len()).rev().find(|at| gives_way(*at)) {
            chosen[at] = later;
        }
    }
    if let Some(at) = chosen.iter().position(|t| t.trailer)
        && chosen[..at].iter().all(|t| !t.watching)
    {
        chosen[..=at].rotate_right(1);
    }
    chosen.into_iter().map(|t| t.id).collect()
}

const DEFAULT_ROWS: [&str; 9] = [
    "watching",
    "for-you",
    "movies",
    "top-rated",
    "series",
    "albums",
    "artists",
    "anime",
    "books",
];
/// Rows that saved preferences can lack and that belong next to another row:
/// the row, the row it follows, and whether it leads Home without that row.
const PLACED: [(&str, &str, bool); 2] =
    [("for-you", "watching", true), ("artists", "albums", false)];
/// Files of one show that arrive with a shorter gap than this arrived together.
pub const ARRIVAL_GAP_HOURS: i32 = 12;

/// Every show of the libraries in `$1`, without the copies in `$2`, with the
/// time its newest episode got a file. `added_at` is the day on which that file
/// came to the storage, so the order of the IDs says nothing about it. An index
/// has the days of each season.
#[macro_export]
macro_rules! ranked_shows {
    () => {
        concat!(
            "WITH arrived AS MATERIALIZED (
                SELECT s.parent_id AS id,max(c.newest_at) AS at FROM entities s
                JOIN season_counts c ON c.season_id=s.id
                WHERE s.kind='season' AND s.available AND s.library_id=ANY($1)
                GROUP BY s.parent_id
             ), ranked AS MATERIALIZED (
                SELECT b.id,b.library_id,coalesce(a.at,b.added_at) AS at,
                    EXISTS(SELECT FROM entity_specs t WHERE t.kind='series' AND t.id=b.id AND t.anime) AS anime
                FROM entities b LEFT JOIN arrived a ON a.id=b.id
                WHERE b.available AND b.kind='series' AND b.library_id=ANY($1) AND b.id NOT IN (SELECT unnest($2::uuid[]))
             ) "
        )
    };
}

/// Shows, the newest arrival first.
pub(super) async fn recent_shows(
    pool: &PgPool,
    libs: &[Uuid],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(concat!(
        ranked_shows!(),
        "SELECT id FROM ranked ORDER BY at DESC,id DESC LIMIT $3 OFFSET $4"
    ))
    .bind(libs)
    .bind(hidden)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// One list of shows per library in the given order, the newest arrival first.
pub async fn recent_shows_by_library(
    pool: &PgPool,
    ids: &[Uuid],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Vec<Uuid>>> {
    sqlx::query_scalar(concat!(
        ranked_shows!(),
        "SELECT ARRAY(SELECT id FROM ranked r WHERE r.library_id=l.id
            ORDER BY at DESC,id DESC LIMIT $3 OFFSET $4)
         FROM unnest($1::uuid[]) WITH ORDINALITY l(id,n) ORDER BY n"
    ))
    .bind(ids)
    .bind(hidden)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Artists by their newest album, the order of the albums row, after their count.
pub async fn recent_artists(
    pool: &PgPool,
    libs: &[Uuid],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    sqlx::query_as(
        "WITH arrived AS MATERIALIZED (
            SELECT e.parent_id AS id,max(e.added_at) AS at FROM entities e
            WHERE e.kind='album' AND e.available AND e.library_id=ANY($1)
              AND e.id NOT IN (SELECT unnest($2::uuid[]))
            GROUP BY e.parent_id
         ), shown AS MATERIALIZED (
            SELECT a.id,a.at FROM arrived a JOIN entities b ON b.id=a.id
            WHERE b.available AND b.kind='artist' AND b.library_id=ANY($1) AND b.id NOT IN (SELECT unnest($2::uuid[])))
         SELECT (SELECT count(*) FROM shown),
            ARRAY(SELECT id FROM shown ORDER BY at DESC,id DESC LIMIT $3 OFFSET $4)",
    )
    .bind(libs)
    .bind(hidden)
    .bind(limit.max(0))
    .bind(offset.max(0))
    .fetch_one(pool)
    .await
}

/// The first of `recent_artists` alone. The newest albums name them, so the
/// rest of the catalog is read only when these belong to too few artists.
pub async fn newest_artists(
    pool: &PgPool,
    libs: &[Uuid],
    hidden: &[Uuid],
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT n.id FROM (
            SELECT e.parent_id AS id,e.added_at AS at FROM entities e
            WHERE e.kind='album' AND e.available AND e.library_id=ANY($1) AND e.id NOT IN (SELECT unnest($2::uuid[]))
            ORDER BY e.added_at DESC,e.id DESC LIMIT 1000) n
         JOIN entities b ON b.id=n.id AND b.available AND b.kind='artist'
            AND b.library_id=ANY($1) AND b.id NOT IN (SELECT unnest($2::uuid[]))
         GROUP BY n.id ORDER BY max(n.at) DESC,n.id DESC LIMIT $3",
    )
    .bind(libs)
    .bind(hidden)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    if found.len() as i64 >= limit {
        return Ok(found);
    }
    Ok(recent_artists(pool, libs, hidden, 0, limit).await?.1)
}

/// Whether a library list holds titles that are as new as their contents.
pub fn by_arrival(kinds: &[&str]) -> bool {
    kinds
        .iter()
        .any(|kind| matches!(*kind, "tv" | "anime" | "artist"))
}

/// The library list's Added key for the root `b`, in the order of the Home
/// rows: a show by its newest episode, an artist by their newest album. An
/// artist without an album of their own comes last in either direction.
pub fn arrival_key(sql: &mut QueryBuilder<Postgres>, order: Direction, hidden: &[Uuid]) {
    sql.push(
        "CASE b.kind WHEN 'series' THEN coalesce((SELECT max(c.newest_at) FROM entities s
            JOIN season_counts c ON c.season_id=s.id
            WHERE s.parent_id=b.id AND s.kind='season' AND s.available),b.added_at)
         WHEN 'artist' THEN coalesce((SELECT max(r.added_at) FROM entities r
            WHERE r.parent_id=b.id AND r.kind='album' AND r.available AND r.id NOT IN (SELECT unnest(",
    )
    .push_bind(hidden.to_vec())
    .push(match order {
        Direction::Asc => "))),'infinity')",
        Direction::Desc => "))),'-infinity')",
    })
    .push(" ELSE b.added_at END");
}

/// The artists from `offset`, one more than `limit`, in the order of
/// `arrival_key` from the newest, read from the albums at once and not for each
/// artist. `None` when the artists with albums end before that.
pub async fn arrived_artists(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
    offset: u32,
    limit: u32,
) -> sqlx::Result<Option<Vec<Uuid>>> {
    let mut sql = QueryBuilder::new(
        "SELECT n.id FROM (SELECT * FROM (
            SELECT e.parent_id AS id,max(e.added_at) AS at FROM entities e
            WHERE e.kind='album' AND e.available AND e.library_id=ANY(",
    );
    sql.push_bind(libs.to_vec())
        .push(") AND e.id NOT IN (SELECT unnest(")
        .push_bind(copies.hidden())
        .push("::uuid[])) GROUP BY e.parent_id) a WHERE id NOT IN (SELECT unnest(")
        .push_bind(copies.hidden())
        .push(
            "::uuid[])) ORDER BY at DESC,id DESC OFFSET 0) n
             CROSS JOIN LATERAL (SELECT FROM entities b",
        );
    scope(&mut sql, libs, &["artist"], copies);
    sql.push(" AND b.id=n.id OFFSET 0) b ORDER BY n.at DESC,n.id DESC LIMIT ")
        .push_bind(i64::from(limit) + 1)
        .push(" OFFSET ")
        .push_bind(i64::from(offset));
    let ids: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
    Ok((ids.len() > limit as usize).then_some(ids))
}

/// Unstarted movies and shows that match the account's recent genres, after
/// their count. Without a match the list is empty: Home has its own rated row.
pub async fn for_you(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    let picks = dashboard::picks(pool, user, libs, &["movie", "series"], offset, limit).await?;
    Ok(if picks.personalized {
        (picks.total, picks.items)
    } else {
        (0, Vec::new())
    })
}

/// Kinds on Home's Continue row.
pub const CONTINUE: [&str; 5] = ["movie", "episode", "music_video", "book", "audiobook"];
/// Rows from listening history. They follow the albums row's preference.
pub const HISTORY: [(&str, media::MusicAlbumShelf); 6] = [
    ("on-this-day", media::MusicAlbumShelf::OnThisDay),
    ("not-lately", media::MusicAlbumShelf::NotLately),
    ("most-played", media::MusicAlbumShelf::MostPlayed),
    ("more-by", media::MusicAlbumShelf::MoreBy),
    ("more-in-genre", media::MusicAlbumShelf::MoreInGenre),
    ("more-from-label", media::MusicAlbumShelf::MoreFromLabel),
];
/// The rows of one kind, newest first.
pub const NEWEST: [(&str, &str); 6] = [
    ("movies", "movie"),
    ("series", "tv"),
    ("albums", "album"),
    ("anime", "anime"),
    ("books", "book"),
    ("audiobooks", "audiobook"),
];

/// Each kind's newest roots. Home's first page and a row's later pages share this order.
pub async fn newest(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&str],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<(String, Vec<Uuid>)>> {
    let (shows, others): (Vec<&str>, Vec<&str>) = kinds
        .iter()
        .copied()
        .partition(|kind| matches!(*kind, "tv" | "anime"));
    let mut rows: Vec<(String, Vec<Uuid>)> = Vec::new();
    if !others.is_empty() {
        rows = sqlx::query_as(concat!(
            "SELECT k,ARRAY(SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1)
             AND b.kind=k AND b.id NOT IN (SELECT unnest($5::uuid[]))
             ORDER BY b.added_at DESC,",
            "b.year",
            " DESC NULLS LAST,b.id LIMIT $3 OFFSET $4)
             FROM unnest($2::text[]) k"
        ))
        .bind(libs)
        .bind(others)
        .bind(limit)
        .bind(offset)
        .bind(hidden)
        .fetch_all(pool)
        .await?;
    }
    if !shows.is_empty() {
        let found: Vec<(String, Vec<Uuid>)> = sqlx::query_as(concat!(
            ranked_shows!(),
            "SELECT k,ARRAY(SELECT id FROM ranked WHERE anime=(k='anime')
                ORDER BY at DESC,id DESC LIMIT $3 OFFSET $4)
             FROM unnest($5::text[]) k"
        ))
        .bind(libs)
        .bind(hidden)
        .bind(limit)
        .bind(offset)
        .bind(shows)
        .fetch_all(pool)
        .await?;
        rows.extend(found);
    }
    Ok(rows)
}

/// Rated films and series, best first, after their count.
pub async fn top_rated(
    pool: &PgPool,
    libs: &[Uuid],
    hidden: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    sqlx::query_as(
        "WITH rated AS NOT MATERIALIZED (SELECT id,rating FROM entities WHERE available AND library_id=ANY($1)
           AND kind IN ('series','movie') AND rating IS NOT NULL AND id NOT IN (SELECT unnest($4::uuid[])))
         SELECT (SELECT count(*) FROM rated),
           ARRAY(SELECT id FROM rated ORDER BY rating DESC NULLS LAST,id LIMIT $2 OFFSET $3)",
    )
    .bind(libs)
    .bind(limit)
    .bind(offset)
    .bind(hidden)
    .fetch_one(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct Preference {
    pub id: String,
    pub shown: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct Home {
    pub sections: Vec<HomeSection>,
    pub hero: Vec<Uuid>,
    pub empty: Option<HomeEmpty>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HomeEmpty {
    NoGrants,
    NoTitles,
    AllHidden,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HomeLayout {
    Continue,
    Posters,
    Squares,
    Ranked,
    Collections,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeSection {
    pub id: std::borrow::Cow<'static, str>,
    pub title: std::borrow::Cow<'static, str>,
    /// The title for other languages. Null when it has no value inside.
    pub title_say: Option<Say>,
    pub layout: HomeLayout,
    pub shelf: Option<std::borrow::Cow<'static, str>>,
    pub total: i64,
    pub more: Option<HomeDestination>,
    /// In an outline: the row's titles, and whether it has any, come with its part.
    pub pending: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeDestination {
    pub group: &'static str,
    pub sort: &'static str,
    /// For a pinned list: the view that opens `list`, saved or smart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
}

/// A pinned list with its row on Home.
pub struct PinnedRow {
    pub key: String,
    pub name: String,
    /// The order of a smart list.
    pub smart: Option<&'static str>,
    pub ids: Vec<Uuid>,
}

#[derive(sqlx::FromRow)]
pub struct PinnedList {
    pub id: Uuid,
    pub name: String,
    pub rules: Option<SqlJson<SmartRules>>,
}

/// Every title of a list's Home row, in the list's order.
pub async fn list_titles(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
    list: &PinnedList,
) -> Result<Vec<Uuid>, ApiError> {
    if let Some(rules) = &list.rules {
        return rules.titles(pool, user, libs, copies, Vec::new()).await;
    }
    let mut ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT b.id FROM list_items m JOIN entities b ON m.origin='saved' AND b.id=m.entity_id
         WHERE m.list_id=$1 AND b.available AND b.library_id=ANY($2){}
         ORDER BY m.position,b.id",
        copies.age_condition("b")
    )))
    .bind(list.id)
    .bind(libs)
    .fetch_all(pool)
    .await?;
    copies.unique(&mut ids);
    Ok(ids)
}

/// The account's pinned lists with their titles, in pinned order. A few are
/// read at once, beside the rest of Home, so a slow rule adds little to it.
pub async fn pinned_lists(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
    part: Option<&str>,
) -> Result<Vec<PinnedRow>, ApiError> {
    if part.is_some_and(|part| part != "outline" && !part.starts_with("list-")) {
        return Ok(Vec::new());
    }
    let mut lists: Vec<PinnedList> = sqlx::query_as(
        "SELECT id,coalesce(name,'List') AS name,rules FROM lists
         WHERE origin='saved' AND account_id=$1 AND type='list' AND pin_position IS NOT NULL
         ORDER BY pin_position,id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let row = |list: &PinnedList, ids| PinnedRow {
        key: format!("list-{}", list.id),
        name: list.name.clone(),
        smart: list.rules.as_ref().map(|rules| rules.title_sort()),
        ids,
    };
    match part {
        Some("outline") => return Ok(lists.iter().map(|list| row(list, Vec::new())).collect()),
        Some(part) => lists.retain(|list| part == format!("list-{}", list.id)),
        None => {}
    }
    let mut rows = Vec::with_capacity(lists.len());
    for some in lists.chunks(3) {
        let titles = futures_util::future::try_join_all(
            some.iter()
                .map(|list| list_titles(pool, user, libs, copies, list)),
        )
        .await?;
        rows.extend(some.iter().zip(titles).map(|(list, ids)| row(list, ids)));
    }
    Ok(rows)
}

pub fn visible(rows: Vec<Preference>) -> Vec<&'static str> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if let Some(&known) = DEFAULT_ROWS.iter().find(|&&id| id == row.id)
            && seen.insert(known)
            && row.shown
        {
            ordered.push(known);
        }
    }
    // A preference from an older app lacks rows added after it was saved.
    ordered.extend(
        DEFAULT_ROWS
            .into_iter()
            .filter(|id| !seen.contains(id) && PLACED.iter().all(|row| row.0 != *id)),
    );
    for (id, after, leads) in PLACED {
        if !seen.contains(id) {
            let at = ordered
                .iter()
                .position(|row| *row == after)
                .map_or(if leads { 0 } else { ordered.len() }, |n| n + 1);
            ordered.insert(at, id);
        }
    }
    ordered
}

/// Albums for the `music` banner, one recently played and one new in turn.
pub fn in_turn(played: &[Uuid], added: &[Uuid], limit: usize) -> Vec<Uuid> {
    let mut seen = HashSet::new();
    (0..played.len().max(added.len()))
        .flat_map(|i| [played.get(i), added.get(i)])
        .flatten()
        .copied()
        .filter(|id| seen.insert(*id))
        .take(limit)
        .collect()
}

impl Page {
    /// Fill the banner from its candidates, and say for each of its titles
    /// whether it has a local trailer. Without candidates its picks stay.
    pub(super) async fn feature(
        &mut self,
        pool: &PgPool,
        candidates: Option<Vec<Title>>,
    ) -> sqlx::Result<()> {
        let mut known = HashMap::new();
        if let Some(mut candidates) = candidates {
            let first: Vec<_> = candidates.iter().take(TITLES).map(|t| t.id).collect();
            known = self.trailers(pool, &first).await?;
            let mark = |titles: &mut [Title], known: &HashMap<_, Option<_>>| {
                for title in titles {
                    title.trailer = matches!(known.get(&title.id), Some(Some(_)));
                }
            };
            mark(&mut candidates, &known);
            // The later ones are only looked at when they can help.
            let first = &candidates[..candidates.len().min(TITLES)];
            if first.iter().filter(|t| t.trailer).count() < WITH_TRAILER {
                let later: Vec<_> = candidates.iter().skip(TITLES).map(|t| t.id).collect();
                known.extend(self.trailers(pool, &later).await?);
                mark(&mut candidates, &known);
            }
            self.put("featured", with_trailers(&candidates));
        } else if let Some(featured) = self.shelves.get("featured") {
            known = self.trailers(pool, featured).await?;
        }
        let Some(featured) = self.shelves.get("featured") else {
            return Ok(());
        };
        for item in &mut self.items {
            if featured.contains(&item.id)
                && let Some(trailer) = known.remove(&item.id)
            {
                item.trailer = Some(trailer.map(|(id, duration_ms)| Trailer { id, duration_ms }));
            }
        }
        Ok(())
    }

    /// The local trailers of these titles, with the file and its length. An
    /// episode takes the trailer of its series.
    async fn trailers(
        &self,
        pool: &PgPool,
        ids: &[Uuid],
    ) -> sqlx::Result<HashMap<Uuid, Option<(Uuid, Option<i64>)>>> {
        let parent = |id: Uuid| self.items.iter().find(|item| item.id == id)?.parent_id;
        let owners: Vec<_> = ids
            .iter()
            .filter_map(|id| {
                let item = self.items.iter().find(|item| item.id == *id)?;
                let owner = match item.kind.as_str() {
                    "movie" => Some((item.id, false)),
                    "tv" | "anime" => Some((item.id, true)),
                    "episode" => item.parent_id.and_then(parent).map(|series| (series, true)),
                    _ => None,
                };
                Some((item.id, item.library_id, owner))
            })
            .collect();
        let found = futures_util::future::try_join_all(owners.into_iter().map(
            |(id, library, owner)| async move {
                let trailer = match owner {
                    Some((owner, series)) => {
                        crate::library::extras::list(pool, library, owner, series, None)
                            .await?
                            .iter()
                            .find_map(|extra| extra.trailer())
                    }
                    None => None,
                };
                std::result::Result::<_, sqlx::Error>::Ok((id, trailer))
            },
        ))
        .await?;
        Ok(found.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_preferences_hide_and_reorder_known_rows() {
        let rows = vec![
            Preference {
                id: "retired".into(),
                shown: true,
            },
            Preference {
                id: "books".into(),
                shown: true,
            },
            Preference {
                id: "summary".into(),
                shown: false,
            },
            Preference {
                id: "albums".into(),
                shown: true,
            },
        ];
        assert_eq!(
            visible(rows),
            [
                "books",
                "albums",
                "artists",
                "watching",
                "for-you",
                "movies",
                "top-rated",
                "series",
                "anime"
            ]
        );
    }

    /// Titles such as "m" for a movie, "s" for a series, with "t" for a
    /// trailer and "w" for one that the account watches. Answers their places.
    fn banner(titles: &str) -> Vec<usize> {
        let titles: Vec<_> = titles
            .split(' ')
            .map(|title| Title {
                id: Uuid::new_v4(),
                kind: title[..1].to_owned(),
                watching: title.contains('w'),
                trailer: title.contains('t'),
            })
            .collect();
        with_trailers(&titles)
            .iter()
            .map(|id| titles.iter().position(|title| title.id == *id).unwrap())
            .collect()
    }

    #[test]
    fn the_banner_prefers_titles_with_a_trailer() {
        // The last two make room, and a trailer comes first.
        assert_eq!(banner("m m m m m m mt mt mt"), [7, 0, 1, 2, 6]);
        // Two are enough, and nothing is swapped.
        assert_eq!(banner("m mt m mt m mt"), [1, 0, 2, 3, 4]);
        // No trailer anywhere changes nothing.
        assert_eq!(banner("m s m s m m"), [0, 1, 2, 3, 4]);
        assert_eq!(banner("mt"), [0]);
    }

    #[test]
    fn a_trailer_displaces_neither_what_is_watched_nor_another_kind() {
        assert_eq!(banner("mw mw mw mw mw mt mt"), [0, 1, 2, 3, 4]);
        // The watched one stays first.
        assert_eq!(banner("mw m m m m mt mt"), [0, 1, 2, 6, 5]);
        // The only series stays, though a movie with a trailer waits.
        assert_eq!(banner("mt s mw mw mw mt"), [0, 1, 2, 3, 4]);
        // Another kind may come in while the first one keeps a seat.
        assert_eq!(banner("m m m m m st mt"), [6, 0, 1, 2, 5]);
    }

    #[test]
    fn watched_titles_with_a_trailer_move_up_behind_the_last_two() {
        assert_eq!(banner("mw mw mw mw mw mw mwt mwt mwt"), [0, 1, 2, 7, 6]);
        // The only movie and the only series stay.
        assert_eq!(banner("sw mw aw aw aw mwt swt"), [0, 1, 2, 6, 5]);
        assert_eq!(banner("aw aw aw mw sw awt awt"), [0, 1, 5, 3, 4]);
    }
}
