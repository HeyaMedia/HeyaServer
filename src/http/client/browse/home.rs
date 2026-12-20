//! Home uses the account's row preferences and the grant-filtered, hydrated shelves.
use super::*;

const DEFAULT_ROWS: [&str; 7] = [
    "watching",
    "movies",
    "top-rated",
    "series",
    "albums",
    "anime",
    "books",
];

/// Kinds on Home's Continue row.
pub(super) const CONTINUE: [&str; 4] = ["movie", "episode", "book", "audiobook"];
/// The rows of one kind, newest first.
const NEWEST: [(&str, &str); 6] = [
    ("movies", "movie"),
    ("series", "tv"),
    ("albums", "album"),
    ("anime", "anime"),
    ("books", "book"),
    ("audiobooks", "audiobook"),
];

/// Each kind's newest roots. Home's first page and a row's later pages share this order.
pub(super) async fn newest(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<(String, Vec<Uuid>)>> {
    sqlx::query_as(
        "SELECT k,ARRAY(SELECT b.id FROM browse_item b WHERE b.kind=k AND b.library_id=ANY($1)
         ORDER BY b.added_at DESC,b.year DESC NULLS LAST,b.id LIMIT $3 OFFSET $4)
         FROM unnest($2::text[]) k",
    )
    .bind(libs)
    .bind(kinds)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

/// Rated films and series, best first, after their count.
pub(super) async fn top_rated(
    pool: &PgPool,
    libs: &[Uuid],
    offset: i64,
    limit: i64,
) -> sqlx::Result<(i64, Vec<Uuid>)> {
    sqlx::query_as(
        "WITH rated AS NOT MATERIALIZED (SELECT id,rating FROM browse_item WHERE library_id=ANY($1)
           AND kind IN ('tv','anime','movie') AND rating IS NOT NULL)
         SELECT (SELECT count(*) FROM rated),
           ARRAY(SELECT id FROM rated ORDER BY rating DESC NULLS LAST,id LIMIT $2 OFFSET $3)",
    )
    .bind(libs)
    .bind(limit)
    .bind(offset)
    .fetch_one(pool)
    .await
}

#[derive(Deserialize)]
struct Preference {
    id: String,
    shown: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Home {
    sections: Vec<HomeSection>,
    hero: Vec<Uuid>,
    empty: Option<HomeEmpty>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum HomeEmpty {
    NoGrants,
    NoTitles,
    AllHidden,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HomeLayout {
    Continue,
    Posters,
    Squares,
    Ranked,
    Collections,
}

#[derive(Serialize, JsonSchema)]
struct HomeSection {
    id: &'static str,
    title: &'static str,
    layout: HomeLayout,
    shelf: Option<&'static str>,
    total: i64,
    more: Option<HomeDestination>,
}

#[derive(Serialize, JsonSchema)]
struct HomeDestination {
    group: &'static str,
    sort: &'static str,
}

fn visible(rows: Vec<Preference>) -> Vec<&'static str> {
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
    ordered.extend(DEFAULT_ROWS.into_iter().filter(|id| !seen.contains(id)));
    ordered
}

impl Page {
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
            Some("top-rated") => top_rated(pool, libs, offset, take).await?,
            section => {
                let (_, kind) = NEWEST
                    .into_iter()
                    .find(|(id, _)| Some(*id) == section)
                    .ok_or_else(invalid)?;
                let total = sqlx::query_scalar(
                    "SELECT count(*) FROM browse_item WHERE library_id=ANY($1) AND kind=$2",
                )
                .bind(libs)
                .bind(kind)
                .fetch_one(pool)
                .await?;
                let mut rows = newest(pool, libs, &[kind], offset, take).await?;
                (total, rows.pop().map(|row| row.1).unwrap_or_default())
            }
        };
        self.section_page(f, limit, total, ids);
        Ok(())
    }

    pub(super) async fn home_layout(&self, pool: &PgPool, user: Uuid) -> sqlx::Result<Home> {
        let saved: Option<SqlJson<Vec<Preference>>> = sqlx::query_scalar(
            "SELECT value FROM profile_entry WHERE account_id=$1 AND section='preferences' AND key='homeRows'",
        ).bind(user).fetch_optional(pool).await?;
        let rows = visible(saved.map(|v| v.0).unwrap_or_default());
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
        let mut push =
            |id, title, layout, key: Option<&'static str>, total, group: Option<&'static str>| {
                if total > 0
                    && key.is_none_or(|k| self.shelves.get(k).is_some_and(|ids| !ids.is_empty()))
                {
                    sections.push(HomeSection {
                        id,
                        title,
                        layout,
                        shelf: key,
                        total,
                        more: group.map(|group| HomeDestination {
                            group,
                            sort: "added",
                        }),
                    });
                }
            };
        use HomeLayout::*;
        for row in rows {
            match row {
                "watching" => {
                    let title = if count("in_progress_book") + count("in_progress_audiobook") > 0 {
                        "Continue"
                    } else {
                        "Continue watching"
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
                "movies" => push(
                    "movies",
                    "Recently added movies",
                    Posters,
                    Some("movie"),
                    count("movie"),
                    Some("movies"),
                ),
                "top-rated" => push(
                    "top-rated",
                    "Top rated in your library",
                    Ranked,
                    Some("top"),
                    count("top"),
                    None,
                ),
                "series" => push(
                    "series",
                    "TV shows",
                    Posters,
                    Some("tv"),
                    count("tv"),
                    Some("series"),
                ),
                "albums" => push(
                    "albums",
                    "Recently added albums",
                    Squares,
                    Some("album"),
                    count("album"),
                    Some("albums"),
                ),
                "anime" => push(
                    "anime",
                    "Anime",
                    Posters,
                    Some("anime"),
                    count("anime"),
                    Some("anime"),
                ),
                "books" => {
                    push(
                        "books",
                        "On the bookshelf",
                        Posters,
                        Some("book"),
                        count("book"),
                        Some("books"),
                    );
                    push(
                        "audiobooks",
                        "Audiobooks",
                        Squares,
                        Some("audiobook"),
                        count("audiobook"),
                        Some("audiobooks"),
                    );
                }
                _ => {}
            }
        }
        let hero = self.shelves["featured"].clone();
        let empty = if self.libraries.is_empty() {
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
                "watching",
                "movies",
                "top-rated",
                "series",
                "anime"
            ]
        );
    }
}
