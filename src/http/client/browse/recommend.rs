//! Recommendation shelves of the movie and TV dashboards. Each shelf is one
//! ranked list over the group's accessible roots, so the dashboard row and its
//! section pages share an order. Load the roots and the history once, then rank
//! in memory.
use super::*;
use crate::http::say::Heading;
use futures_util::{StreamExt, stream};
use sqlx::AssertSqlSafe;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// The fewest titles that make a row.
const MINIMUM: usize = 6;
/// Titles in a row on the dashboard.
const ROW: usize = 16;
/// The most titles of one "Because you watched" shelf.
const SIMILAR: usize = 48;
/// Recently finished titles that take turns as the seed of a row.
const SEEDS: usize = 10;
/// Seeds that are read at the same time.
const SEEDS_AHEAD: usize = 3;
/// The lowest primary rating of Top unwatched, 0 to 100.
const HIGH_RATING: f32 = 70.0;

/// Top-billed actors, directors and creators.
const KEY_CREDIT: &str = "((c.role='cast' AND c.ordinal<8)
    OR (c.role='crew' AND lower(c.job) IN ('director','co-director','creator')))";

#[derive(sqlx::FromRow)]
struct Root {
    id: Uuid,
    title: String,
    rating: Option<f32>,
    released: bool,
    anime: bool,
    genres: Vec<String>,
}

#[derive(Clone, Copy)]
enum Role {
    Actor,
    /// The director of a movie, or the creator of a series.
    Maker,
}

pub struct Row {
    pub(super) id: String,
    pub(super) title: Heading,
    pub(super) total: i64,
    pub(super) items: Vec<Uuid>,
}

pub struct Recommend<'a> {
    pool: &'a PgPool,
    libs: &'a [Uuid],
    copies: &'a copies::Copies,
    movies: bool,
    /// Accessible roots, the latest release first.
    roots: Vec<Root>,
    index: HashMap<Uuid, usize>,
    /// Titles the account started, finished or disliked.
    seen: HashSet<Uuid>,
    /// Finished titles, the latest first.
    finished: Vec<Uuid>,
}

impl<'a> Recommend<'a> {
    pub async fn load(
        pool: &'a PgPool,
        user: Uuid,
        libs: &'a [Uuid],
        copies: &'a copies::Copies,
        movies: bool,
    ) -> sqlx::Result<Recommend<'a>> {
        let roots = sqlx::query_as::<_, Root>(sqlx::AssertSqlSafe(format!(
            "SELECT b.id,b.display_title AS title,b.rating,
                    coalesce(b.release_date<=current_date,false) AS released,
                    coalesce(s.anime,false) AS anime,
                    ARRAY(SELECT d.value FROM entity_fields d
                          WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='genre' ORDER BY d.ordinal) AS genres
             FROM entities b LEFT JOIN entity_specs s ON s.kind='series' AND s.id=b.id
             WHERE b.available AND b.library_id=ANY($1) AND b.kind=$2{}
             ORDER BY b.release_date DESC NULLS LAST,b.id DESC",
            copies.age_condition("b")
        )))
        .bind(libs)
        .bind(if movies { "movie" } else { "series" })
        .fetch_all(pool);
        // Activity on any episode counts for its series.
        let history = sqlx::query_as::<_, (Uuid, bool)>(
            "WITH places AS MATERIALIZED (
                -- By season first, so that each season is looked up once.
                SELECT p.season_id AS season,NULL::uuid AS movie,
                       max(p.updated_at) FILTER(WHERE p.finished OR p.play_count>0) AS finished_at
                FROM account_items p
                WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND NOT p.of_song AND p.season_id IS NOT NULL
                  AND (p.finished OR p.position>0 OR p.play_count>0)
                  AND p.entity_id NOT IN (SELECT id FROM entities WHERE kind='episode' AND NOT available)
                GROUP BY p.season_id
                UNION ALL
                SELECT NULL,b.id,
                       max(p.updated_at) FILTER(WHERE p.finished OR p.play_count>0)
                FROM (SELECT * FROM account_items WHERE position_unit IS NOT NULL) p
                CROSS JOIN LATERAL (SELECT id FROM entities
                    WHERE id=p.entity_id AND available AND library_id=ANY($2)
                      AND kind='movie' OFFSET 0) b
                WHERE p.account_id=$1
                  -- A long history is nearly all songs.
                  AND NOT p.of_song AND p.season_id IS NULL
                  AND (p.finished OR p.position>0 OR p.play_count>0)
                GROUP BY b.id
             ), activity AS (
                SELECT coalesce(p.movie,s.parent_id) AS id,max(p.finished_at) AS finished_at
                FROM places p
                LEFT JOIN LATERAL (SELECT parent_id FROM entities
                    WHERE id=p.season AND library_id=ANY($2) OFFSET 0) s
                    ON true
                GROUP BY 1
             )
             SELECT id,finished_at IS NOT NULL FROM (
                SELECT id,finished_at FROM activity WHERE id IS NOT NULL
                UNION ALL
                SELECT m.entity_id,NULL FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
                WHERE l.account_id=$1 AND l.type='disliked' AND m.entity_id IS NOT NULL
             ) h ORDER BY finished_at DESC NULLS LAST,id",
        )
        .bind(user)
        .bind(libs)
        .fetch_all(pool);
        let (mut roots, history) = tokio::try_join!(roots, history)?;
        roots.retain(|root| copies.primary(root.id) == root.id);
        let index = roots.iter().enumerate().map(|(n, r)| (r.id, n)).collect();
        let mut this = Self {
            pool,
            libs,
            copies,
            movies,
            roots,
            index,
            seen: HashSet::new(),
            finished: Vec::new(),
        };
        let mut known = HashSet::new();
        for (id, finished) in history {
            let id = copies.primary(id);
            this.seen.insert(id);
            if finished && this.index.contains_key(&id) && known.insert(id) {
                this.finished.push(id);
            }
        }
        Ok(this)
    }

    fn root(&self, id: Uuid) -> Option<&Root> {
        self.index.get(&id).map(|&n| &self.roots[n])
    }

    /// Unstarted titles that match, the highest rating first.
    fn unseen(&self, matches: impl Fn(&Root) -> bool) -> Vec<Uuid> {
        let mut found: Vec<_> = self
            .roots
            .iter()
            .filter(|r| !self.seen.contains(&r.id) && matches(r))
            .collect();
        found.sort_by(|a, b| {
            let rating = |r: &Root| r.rating.unwrap_or(-1.0);
            rating(b).total_cmp(&rating(a)).then(a.id.cmp(&b.id))
        });
        found.into_iter().map(|r| r.id).collect()
    }

    fn recently_released(&self) -> Vec<Uuid> {
        self.roots
            .iter()
            .filter(|r| r.released)
            .map(|r| r.id)
            .collect()
    }

    fn top_unwatched(&self) -> Vec<Uuid> {
        self.unseen(|r| r.rating.is_some_and(|rating| rating >= HIGH_RATING))
    }

    fn genre(&self, genre: &str) -> Vec<Uuid> {
        self.unseen(|r| r.genres.iter().any(|g| g == genre))
    }

    /// The provider's recommendations that are in the library, then titles
    /// that share key people and genres with the seed.
    async fn similar(&self, seed: Uuid) -> Result<Vec<Uuid>, ApiError> {
        let Some(source) = self.root(seed) else {
            return Ok(Vec::new());
        };
        let (mut links, _) = crate::metadata::display_links(self.pool, seed).await?;
        let linked = resolve_related(self.pool, self.libs, self.copies, &mut links).await?;
        let mut used = HashSet::from([seed]);
        let mut ids: Vec<Uuid> = linked
            .into_iter()
            .map(|id| self.copies.primary(id))
            .filter(|id| self.index.contains_key(id) && !self.seen.contains(id) && used.insert(*id))
            .collect();
        let people: HashMap<Uuid, i64> = sqlx::query_as::<_, (Uuid, i64)>(AssertSqlSafe(format!(
            "SELECT c.entity_id,
                    3*count(DISTINCT c.person_id) FILTER(WHERE c.role='crew')
                    +count(DISTINCT c.person_id) FILTER(WHERE c.role='cast')
             FROM (SELECT DISTINCT person_id FROM item_credits c
                   WHERE c.credit_type='person' AND c.entity_id=$1 AND {KEY_CREDIT}) s
             JOIN item_credits c ON c.credit_type='person' AND c.person_id=s.person_id AND {KEY_CREDIT}
             GROUP BY c.entity_id"
        )))
        .bind(seed)
        .fetch_all(self.pool)
        .await?
        .into_iter()
        .collect();
        let genres: HashSet<&str> = source.genres.iter().map(String::as_str).collect();
        let mut close: Vec<(i64, &Root)> = self
            .roots
            .iter()
            .filter(|r| {
                r.anime == source.anime && !self.seen.contains(&r.id) && !used.contains(&r.id)
            })
            .filter_map(|r| {
                let shared = r
                    .genres
                    .iter()
                    .filter(|g| genres.contains(g.as_str()))
                    .count() as i64;
                let score = shared + people.get(&r.id).copied().unwrap_or_default();
                (score >= 2).then_some((score, r))
            })
            .collect();
        close.sort_by(|a, b| {
            let rating = |r: &Root| r.rating.unwrap_or(-1.0);
            b.0.cmp(&a.0)
                .then_with(|| rating(b.1).total_cmp(&rating(a.1)))
                .then(a.1.id.cmp(&b.1.id))
        });
        ids.extend(close.into_iter().map(|(_, r)| r.id));
        ids.truncate(SIMILAR);
        Ok(ids)
    }

    fn credit_filter(&self, role: Role) -> &'static str {
        match role {
            Role::Actor => "c.role='cast' AND c.ordinal<8",
            Role::Maker if self.movies => {
                "c.role='crew' AND lower(c.job) IN ('director','co-director')"
            }
            Role::Maker => "c.role='crew' AND lower(c.job)='creator'",
        }
    }

    async fn person(&self, role: Role, person: Uuid) -> sqlx::Result<Vec<Uuid>> {
        let credited: HashSet<Uuid> = sqlx::query_scalar::<_, Uuid>(AssertSqlSafe(format!(
            "SELECT c.entity_id FROM item_credits c WHERE c.credit_type='person' AND c.person_id=$1 AND {}",
            self.credit_filter(role)
        )))
        .bind(person)
        .fetch_all(self.pool)
        .await?
        .into_iter()
        .collect();
        Ok(self.unseen(|r| credited.contains(&r.id)))
    }

    /// People in at least two finished titles, the most frequent first.
    async fn frequent(&self, role: Role) -> sqlx::Result<Vec<(Uuid, String)>> {
        if self.finished.len() < 2 {
            return Ok(Vec::new());
        }
        sqlx::query_as(AssertSqlSafe(format!(
            "WITH top AS MATERIALIZED (
                SELECT c.person_id,count(DISTINCT c.entity_id) AS titles FROM item_credits c
                WHERE c.credit_type='person' AND c.entity_id=ANY($1) AND {}
                GROUP BY c.person_id HAVING count(DISTINCT c.entity_id)>=2
                ORDER BY titles DESC,c.person_id LIMIT 6
             )
             SELECT p.id,p.name FROM top JOIN people p ON p.id=top.person_id
             ORDER BY top.titles DESC,p.id",
            self.credit_filter(role)
        )))
        .bind(&self.finished[..self.finished.len().min(200)])
        .fetch_all(self.pool)
        .await
    }

    /// Genres of at least two finished titles, the most frequent first.
    fn favorite_genres(&self) -> Vec<&str> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for root in self.finished.iter().filter_map(|id| self.root(*id)) {
            for genre in &root.genres {
                *counts.entry(genre).or_default() += 1;
            }
        }
        let mut genres: Vec<_> = counts.into_iter().filter(|(_, n)| *n >= 2).collect();
        genres.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        genres.into_iter().take(5).map(|(genre, _)| genre).collect()
    }

    /// Keep a row of enough titles that no row above it shows.
    fn row(
        shown: &mut HashSet<Uuid>,
        rows: &mut Vec<Row>,
        id: String,
        title: Heading,
        ranked: Vec<Uuid>,
    ) -> bool {
        let items: Vec<Uuid> = ranked
            .iter()
            .copied()
            .filter(|id| !shown.contains(id))
            .take(ROW)
            .collect();
        if items.len() < MINIMUM {
            return false;
        }
        shown.extend(&items);
        rows.push(Row {
            id,
            title,
            total: ranked.len() as i64,
            items,
        });
        true
    }

    /// The rows in page order. `shown` holds the titles of the rows above.
    /// `top` is false when the page already has a Top rated row of unstarted
    /// titles.
    pub async fn rows(&self, mut shown: HashSet<Uuid>, top: bool) -> Result<Vec<Row>, ApiError> {
        let mut rows = Vec::new();
        Self::row(
            &mut shown,
            &mut rows,
            "recently-released".into(),
            "Recently released".into(),
            self.recently_released(),
        );
        // The first seed moves by one each day.
        let day = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs() / 86_400);
        let mut seeds: Vec<Uuid> = self.finished.iter().copied().take(SEEDS).collect();
        if !seeds.is_empty() {
            let turn = (day % seeds.len() as u64) as usize;
            seeds.rotate_left(turn);
        }
        // A seed can leave too few titles for a row, so the next ones are read
        // ahead. What a seed ranks does not depend on the rows before it.
        let reads: Vec<_> = seeds
            .into_iter()
            .filter_map(|seed| Some((seed, self.root(seed)?)))
            .map(|(seed, source)| async move { (seed, source, self.similar(seed).await) })
            .collect();
        let mut reads = stream::iter(reads).buffered(SEEDS_AHEAD);
        let mut because = 0;
        while let Some((seed, source, ranked)) = reads.next().await {
            let title = Heading::one(
                format!("Because you watched {}", source.title),
                "because_watched",
                "title",
                &*source.title,
            );
            let ranked = ranked?;
            if Self::row(
                &mut shown,
                &mut rows,
                format!("because-{seed}"),
                title,
                ranked,
            ) {
                because += 1;
                if because == 2 {
                    break;
                }
            }
        }
        drop(reads);
        if top {
            Self::row(
                &mut shown,
                &mut rows,
                "top-unwatched".into(),
                "Top unwatched".into(),
                self.top_unwatched(),
            );
        }
        let maker = if self.movies {
            ("directed", "Directed by", "directed_by")
        } else {
            ("created", "Created by", "created_by")
        };
        let (actors, makers) =
            tokio::try_join!(self.frequent(Role::Actor), self.frequent(Role::Maker))?;
        for (role, people, (key, label, code)) in [
            (Role::Actor, actors, ("starring", "Starring", "starring")),
            (Role::Maker, makers, maker),
        ] {
            for (person, name) in people {
                let ranked = self.person(role, person).await?;
                if Self::row(
                    &mut shown,
                    &mut rows,
                    format!("{key}-{person}"),
                    Heading::one(format!("{label} {name}"), code, "name", &*name),
                    ranked,
                ) {
                    break;
                }
            }
        }
        let mut genres = 0;
        for genre in self.favorite_genres() {
            if Self::row(
                &mut shown,
                &mut rows,
                format!("genre-{genre}"),
                Heading::one(format!("More {genre}"), "more_genre", "genre", genre),
                self.genre(genre),
            ) {
                genres += 1;
                if genres == 2 {
                    break;
                }
            }
        }
        Ok(rows)
    }

    /// The whole list behind a row's section ID.
    pub async fn section(&self, id: &str) -> Result<Vec<Uuid>, ApiError> {
        Ok(match id {
            "recently-released" => self.recently_released(),
            "top-unwatched" => self.top_unwatched(),
            _ => {
                let (key, value) = id.split_once('-').ok_or_else(invalid)?;
                let uuid = || Uuid::parse_str(value).map_err(|_| invalid());
                match key {
                    "genre" => self.genre(value),
                    "starring" => self.person(Role::Actor, uuid()?).await?,
                    "directed" if self.movies => self.person(Role::Maker, uuid()?).await?,
                    "created" if !self.movies => self.person(Role::Maker, uuid()?).await?,
                    "because" => {
                        let seed = self.copies.primary(uuid()?);
                        // Only an accessible title can seed a list.
                        self.root(seed).ok_or_else(invalid)?;
                        self.similar(seed).await?
                    }
                    _ => return Err(invalid()),
                }
            }
        })
    }
}
