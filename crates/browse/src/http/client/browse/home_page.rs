use super::*;
use crate::http::say::Heading;
use ::server::http::client::browse::home::*;
use ::server::ranked_shows;
impl Screen {
    /// The shelf of the `tonight` or `music` banner. Other choices have none.
    pub(super) async fn banner_picks(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        choice: &str,
    ) -> Result<(), ApiError> {
        match choice {
            "tonight" => {
                let ids = progress::continuing(
                    pool,
                    user,
                    libs,
                    &mut BTreeMap::new(),
                    &["movie", "episode"],
                    0,
                    4,
                )
                .await?;
                self.put("tonight", ids);
            }
            "music" => {
                let (played, _) = media::MusicAlbumShelf::RecentlyPlayed
                    .read(pool, user, libs, copies, 0, 6)
                    .await?;
                let added = newest(pool, libs, &["album"], copies.hidden(), 0, 6)
                    .await?
                    .pop()
                    .map(|row| row.1)
                    .unwrap_or_default();
                self.put("music_banner", in_turn(&played, &added, 6));
            }
            _ => {}
        }
        Ok(())
    }

    /// The first page of the For you and Recently added artists rows.
    pub(super) async fn home_picks(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> sqlx::Result<()> {
        if part.is_none_or(|part| part == "for-you") {
            let (total, ids) = for_you(pool, user, libs, 0, 16).await?;
            self.totals.insert("for_you".into(), total);
            self.put("for_you", ids);
        }
        if part.is_none_or(|part| part == "artists") {
            let (total, ids) = recent_artists(pool, libs, copies.hidden(), 0, 16).await?;
            self.totals.insert("recent_artists".into(), total);
            self.put("recent_artists", ids);
        }
        Ok(())
    }

    /// A shelf for each pinned list. An empty one gets no row.
    pub(super) fn put_pinned(&mut self, rows: Vec<PinnedRow>) {
        for mut row in rows {
            self.totals.insert(row.key.clone(), row.ids.len() as i64);
            row.ids.truncate(16);
            self.put(&row.key, std::mem::take(&mut row.ids));
            self.pinned.push(row);
        }
    }

    /// The newest shows: all of them and each TV library's own shelf.
    /// With `newest`, also the TV and anime rows of new arrivals: every show
    /// is ranked by its newest episode once for all of them.
    pub(super) async fn home_shows(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        hidden: &[Uuid],
        newest: bool,
    ) -> sqlx::Result<()> {
        let kinds: &[&str] = if newest { &["tv", "anime"] } else { &[] };
        let keys: Vec<String> = std::iter::once("shows".into())
            .chain(kinds.iter().map(|kind| kind.to_string()))
            .chain(
                self.libraries
                    .iter()
                    .filter(|l| libs.contains(&l.id) && matches!(l.kind.as_str(), "tv" | "anime"))
                    .take(36)
                    .map(|l| l.id.to_string()),
            )
            .collect();
        let rows: Vec<(String, Vec<Uuid>)> = sqlx::query_as(concat!(
            ranked_shows!(),
            "SELECT k,ARRAY(SELECT id FROM ranked r WHERE CASE k WHEN 'shows' THEN true
                    WHEN 'tv' THEN NOT r.anime WHEN 'anime' THEN r.anime
                    ELSE r.library_id::text=k END
                ORDER BY at DESC,id DESC
                LIMIT CASE WHEN k IN ('shows','tv','anime') THEN 16 ELSE 12 END)
             FROM unnest($3::text[]) k"
        ))
        .bind(libs)
        .bind(hidden)
        .bind(keys)
        .fetch_all(pool)
        .await?;
        self.shelves.extend(rows);
        Ok(())
    }

    /// Say what is new in each show on a recently added shelf.
    pub(super) async fn mark_arrivals(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> sqlx::Result<()> {
        let section = f.section.as_deref();
        let recent = |key: &str| key == "recent" || Uuid::parse_str(key).is_ok();
        let library = |id: &str| id == "recent" || id.starts_with("library-");
        let tv = f.group.as_deref() == Some("tv");
        let shelves: Vec<&Vec<Uuid>> = match f.view {
            View::Home if section.is_none() => self
                .shelves
                .iter()
                .filter(|(key, _)| {
                    matches!(key.as_str(), "tv" | "anime" | "shows") || Uuid::parse_str(key).is_ok()
                })
                .map(|(_, ids)| ids)
                .collect(),
            View::Home if matches!(section, Some("series" | "anime")) => {
                self.shelves.get("results").into_iter().collect()
            }
            View::Dashboard if tv && section.is_none() => self
                .shelves
                .iter()
                .filter(|(key, _)| recent(key))
                .map(|(_, ids)| ids)
                .collect(),
            View::Dashboard if tv && section.is_some_and(library) => {
                self.shelves.get("results").into_iter().collect()
            }
            _ => return Ok(()),
        };
        let shows: Vec<Uuid> = shelves.into_iter().flatten().copied().collect();
        if shows.is_empty() {
            return Ok(());
        }
        #[derive(sqlx::FromRow)]
        struct Marked {
            series: Uuid,
            #[sqlx(flatten)]
            addition: RecentlyAdded,
        }
        // The newest burst of a show decides. It is the whole show when nothing
        // came before it, and a new season when the season has nothing older.
        // Episodes whose files are gone still count as history.
        let marked: Vec<Marked> = sqlx::query_as(
            "WITH eps AS MATERIALIZED (
                SELECT s.series,s.season,e.id,t.episode_number,s.season_number,e.added_at,e.available
                FROM (SELECT s.parent_id AS series,s.id AS season,n.season_number
                      FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id
                      WHERE s.parent_id=ANY($1) AND s.kind='season' AND s.library_id=ANY($2)
                      OFFSET 0) s
                JOIN entities e ON e.parent_id=s.season AND e.kind='episode'
                JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
             ), placed AS (
                -- Every episode knows the newest one of its show. Joined to it, each
                -- episode was compared with every show.
                SELECT series,season,added_at,available,
                       max(added_at) FILTER(WHERE available) OVER (PARTITION BY series) AS newest,
                       first_value(id) OVER latest AS newest_id,
                       first_value(season) OVER latest AS newest_season,
                       min(added_at) OVER (PARTITION BY series) AS first,
                       added_at-lag(added_at) OVER (PARTITION BY series ORDER BY added_at) AS gap
                FROM eps
                WINDOW latest AS (PARTITION BY series ORDER BY available DESC,added_at DESC,
                                  season_number DESC,episode_number DESC)
             ), bursts AS (
                SELECT *,max(added_at) FILTER(WHERE (gap IS NULL OR gap>make_interval(hours=>$3))
                           AND added_at<=newest) OVER (PARTITION BY series) AS since
                FROM placed WHERE newest IS NOT NULL
             ), counted AS (
                SELECT series,since=first AS whole,
                       min(added_at) FILTER(WHERE season=newest_season)>=since AS new_season,
                       count(*) FILTER(WHERE available AND added_at>=since
                           AND (since=first OR season=newest_season)) AS episodes,
                       newest AS added_at,newest_season AS season,newest_id AS id
                FROM bursts GROUP BY series,since,first,newest,newest_season,newest_id
             ), named AS (
                SELECT c.*,n.season_number,t.episode_number,e.display_title AS title,
                       CASE WHEN whole THEN 'series' WHEN new_season THEN 'season'
                            WHEN episodes>1 THEN 'episodes' ELSE 'episode' END AS kind
                FROM counted c JOIN entities e ON e.id=c.id JOIN entity_specs t ON t.kind='episode' AND t.id=c.id
                JOIN entity_specs n ON n.kind='season' AND n.id=c.season
             )
             SELECT series,kind,added_at,episodes,
                    CASE WHEN kind<>'series' THEN season END AS season_id,
                    CASE WHEN kind<>'series' THEN season_number END AS season_number,
                    CASE WHEN kind='episode' THEN id END AS episode_id,
                    CASE WHEN kind='episode' THEN episode_number END AS episode_number,
                    CASE WHEN kind='episode' THEN title END AS episode_title
             FROM named",
        )
        .bind(shows)
        .bind(libs)
        .bind(ARRIVAL_GAP_HOURS)
        .fetch_all(pool)
        .await?;
        let mut marked: std::collections::HashMap<_, _> = marked
            .into_iter()
            .map(|row| (row.series, row.addition))
            .collect();
        for item in &mut self.items {
            item.recently_added = marked.remove(&item.id);
        }
        Ok(())
    }

    /// One page of a Home section, in the order of the row on Home.
    pub(super) async fn home_section(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let (limit, offset, take) = section_window(f);
        let (total, ids) = match f.section.as_deref() {
            Some("watching") => {
                let mut totals = BTreeMap::new();
                let ids =
                    progress::continuing(pool, user, libs, &mut totals, &CONTINUE, offset, take)
                        .await?;
                (totals.values().sum(), ids)
            }
            Some("top-rated") => top_rated(pool, libs, f.copies.hidden(), offset, take).await?,
            Some("for-you") => for_you(pool, user, libs, offset, take).await?,
            Some(key) if key.starts_with("list-") => {
                let id = crate::http::profile::named_id(key, "list").ok_or_else(invalid)?;
                let list: PinnedList = sqlx::query_as(
                    "SELECT id,coalesce(name,'List') AS name,rules FROM lists
                     WHERE origin='saved' AND id=$1 AND account_id=$2 AND type='list'",
                )
                .bind(id)
                .bind(user)
                .fetch_optional(pool)
                .await?
                .ok_or_else(hidden)?;
                let ids = list_titles(pool, user, libs, &f.copies, &list).await?;
                let total = ids.len() as i64;
                let page = ids
                    .into_iter()
                    .skip(offset as usize)
                    .take(take as usize)
                    .collect();
                (total, page)
            }
            Some("artists") => recent_artists(pool, libs, f.copies.hidden(), offset, take).await?,
            Some(id) if HISTORY.iter().any(|row| row.0 == id) => {
                let (_, shelf) = HISTORY
                    .into_iter()
                    .find(|row| row.0 == id)
                    .ok_or_else(invalid)?;
                let (ids, total) = shelf
                    .read(pool, user, libs, &f.copies, offset, take)
                    .await?;
                (total, ids)
            }
            section => {
                let (_, kind) = NEWEST
                    .into_iter()
                    .find(|(id, _)| Some(*id) == section)
                    .ok_or_else(invalid)?;
                let total = sqlx::query_scalar(
                    "SELECT count(*) FROM entities b WHERE b.available AND b.library_id=ANY($1)
                     AND b.kind=CASE WHEN $2 IN ('tv','anime') THEN 'series' ELSE $2 END
                     AND (b.kind<>'series' OR ($2='anime')=EXISTS(
                         SELECT FROM entity_specs s WHERE s.kind='series' AND s.id=b.id AND s.anime))
                     AND b.id NOT IN (SELECT unnest($3::uuid[]))",
                )
                .bind(libs)
                .bind(kind)
                .bind(f.copies.hidden())
                .fetch_one(pool)
                .await?;
                let mut rows = newest(pool, libs, &[kind], f.copies.hidden(), offset, take).await?;
                (total, rows.pop().map(|row| row.1).unwrap_or_default())
            }
        };
        self.section_page(f, limit, total, ids);
        Ok(())
    }

    pub(super) async fn home_layout(
        &self,
        pool: &PgPool,
        user: Uuid,
        part: Option<&str>,
    ) -> sqlx::Result<Home> {
        let outline = part == Some("outline");
        let saved: Vec<Preference> = sqlx::query_as(
            "SELECT r.value AS id,s.value IS DISTINCT FROM 'false' AS shown FROM config c
             CROSS JOIN LATERAL generate_series(1,CASE WHEN c.value ~ '^[0-9]{1,2}$'
                                                       THEN c.value::integer ELSE 0 END) i(n)
             JOIN config r ON r.account_id=c.account_id AND r.key='home_row_'||i.n
             LEFT JOIN config s ON s.account_id=r.account_id AND s.key=r.key||'_shown'
             WHERE c.account_id=$1 AND c.key='home_rows' ORDER BY i.n",
        )
        .bind(user)
        .fetch_all(pool)
        .await?;
        let rows = visible(saved);
        let count = |key: &str| self.totals.get(key).copied().unwrap_or_default();
        let in_progress: i64 = self
            .totals
            .iter()
            .filter(|(k, _)| k.starts_with("in_progress_"))
            .map(|(_, n)| n)
            .sum();
        let titles = ["movie", "tv", "anime", "artist", "book", "audiobook"]
            .into_iter()
            .map(count)
            .sum::<i64>();
        let mut sections = Vec::new();
        let mut push = |id: &'static str,
                        title: Heading,
                        layout,
                        key: Option<&'static str>,
                        total,
                        more: Option<(&'static str, &'static str)>| {
            let shown = if outline {
                // Leave out only what the catalog's counts rule out.
                match id {
                    "watching" => titles > 0,
                    "artists" => count("artist") > 0,
                    "for-you" | "top-rated" => count("movie") + count("tv") + count("anime") > 0,
                    _ if HISTORY.iter().any(|row| row.0 == id) => count("album") > 0,
                    _ => total > 0,
                }
            } else {
                total > 0
                    && key.is_none_or(|k| self.shelves.get(k).is_some_and(|ids| !ids.is_empty()))
            };
            if shown {
                sections.push(HomeSection {
                    id: id.into(),
                    title: title.title,
                    title_say: title.say,
                    layout,
                    shelf: key.map(Into::into),
                    total,
                    more: more.map(|(group, sort)| HomeDestination {
                        group,
                        sort,
                        view: None,
                        list: None,
                    }),
                    pending: outline,
                });
            }
        };
        use HomeLayout::*;
        for row in rows {
            match row {
                "watching" => {
                    let title = if count("in_progress_book") + count("in_progress_audiobook") > 0 {
                        "Continue".into()
                    } else {
                        "Continue watching".into()
                    };
                    push(
                        "watching",
                        title,
                        Continue,
                        Some("continuing"),
                        in_progress,
                        None,
                    );
                }
                "for-you" => push(
                    "for-you",
                    "For you".into(),
                    Posters,
                    Some("for_you"),
                    count("for_you"),
                    None,
                ),
                "artists" => push(
                    "artists",
                    "Recently added artists".into(),
                    Squares,
                    Some("recent_artists"),
                    count("recent_artists"),
                    Some(("music", "added")),
                ),
                "movies" => push(
                    "movies",
                    "Recently added movies".into(),
                    Posters,
                    Some("movie"),
                    count("movie"),
                    Some(("movies", "added")),
                ),
                "top-rated" => push(
                    "top-rated",
                    "Top rated in your library".into(),
                    Ranked,
                    Some("top"),
                    count("top"),
                    None,
                ),
                "series" => push(
                    "series",
                    "TV shows".into(),
                    Posters,
                    Some("tv"),
                    count("tv"),
                    Some(("series", "added")),
                ),
                "albums" => {
                    push(
                        "albums",
                        "Recently added albums".into(),
                        Squares,
                        Some("album"),
                        count("album"),
                        Some(("albums", "added")),
                    );
                    for (id, shelf) in HISTORY {
                        let (key, label) = shelf.label();
                        let title = match self.headings.get(key) {
                            Some(title) => title.clone(),
                            None if outline => label.into(),
                            None => continue,
                        };
                        push(
                            id,
                            title,
                            Squares,
                            Some(key),
                            count(key),
                            Some(("albums", key)),
                        );
                    }
                }
                "anime" => push(
                    "anime",
                    "Anime".into(),
                    Posters,
                    Some("anime"),
                    count("anime"),
                    Some(("anime", "added")),
                ),
                "books" => {
                    push(
                        "books",
                        "On the bookshelf".into(),
                        Posters,
                        Some("book"),
                        count("book"),
                        Some(("books", "added")),
                    );
                    push(
                        "audiobooks",
                        "Audiobooks".into(),
                        Squares,
                        Some("audiobook"),
                        count("audiobook"),
                        Some(("audiobooks", "added")),
                    );
                }
                _ => {}
            }
        }
        // Pinned lists follow For you, or Continue when For you is hidden.
        let at = sections
            .iter()
            .rposition(|row| matches!(row.id.as_ref(), "for-you" | "watching"))
            .map_or(0, |n| n + 1);
        let pinned: Vec<HomeSection> = self
            .pinned
            .iter()
            .filter_map(|row| {
                let total = count(&row.key);
                let shown = self
                    .shelves
                    .get(&row.key)
                    .is_some_and(|ids| !ids.is_empty());
                (outline || total > 0 && shown).then(|| HomeSection {
                    id: row.key.clone().into(),
                    title: row.name.clone().into(),
                    title_say: Heading::name(&row.name).say,
                    layout: Posters,
                    shelf: Some(row.key.clone().into()),
                    total,
                    more: Some(HomeDestination {
                        group: "all",
                        sort: row.smart.unwrap_or("manual"),
                        view: Some(if row.smart.is_some() {
                            "smart"
                        } else {
                            "saved"
                        }),
                        list: Some(row.key.clone()),
                    }),
                    pending: outline,
                })
            })
            .collect();
        sections.splice(at..at, pinned);
        let hero = self.shelves["featured"].clone();
        let empty = if part.is_some() && !outline {
            None
        } else if self.libraries.is_empty() {
            Some(HomeEmpty::NoGrants)
        } else if titles == 0 && sections.is_empty() {
            Some(HomeEmpty::NoTitles)
        } else if sections.is_empty() && hero.is_empty() {
            Some(HomeEmpty::AllHidden)
        } else {
            None
        };
        Ok(Home {
            sections,
            hero,
            empty,
        })
    }
}
