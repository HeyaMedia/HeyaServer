//! Smart playlists and lists: songs, or movies and series, picked by rules each
//! time they are read. The three automatic song lists are rules too, so a client
//! can show and change any of them.
use super::*;
use crate::http::sonic;
use filters::LibraryFilters;
use std::collections::HashMap;

const MAX_RULES: usize = 20;
const MAX_SONGS: u32 = 500;
const DEFAULT_SONGS: u32 = 100;
/// Songs a "sounds like" rule accepts, closest first.
const SIMILAR_SONGS: usize = 200;
/// Plays that make a song a favorite without a heart or a thumbs up.
const FAVORITE_PLAYS: i32 = 5;
/// Fresh Music leaves out songs heard within these days.
const FRESH_DAYS: i32 = 30;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SmartMatch {
    #[default]
    All,
    Any,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SmartSort {
    /// Newest in the library first, albums kept together. A show counts by its
    /// newest episode.
    Added,
    /// Last played first.
    Played,
    /// Most played first.
    Plays,
    Title,
    /// Newest release first.
    Year,
    /// A new order each day.
    Random,
    /// The closest sound first. Needs a `describe` or `similar` rule.
    Closest,
    /// Movies and series only: highest primary rating first.
    Rating,
    /// Movies and series only: longest first.
    Length,
}

/// What a list of titles holds. Rules without it pick songs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SmartMedia {
    Movies,
    /// Series that are not anime.
    Shows,
    Anime,
    /// Movies, shows and anime.
    Video,
}

impl SmartMedia {
    /// The library group of the same titles.
    fn group(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::Shows => "series",
            Self::Anime => "anime",
            Self::Video => "video",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SmartField {
    /// Added within `days`.
    Added,
    /// Last played within `days`.
    Played,
    /// Play count between `from` and `to`.
    Plays,
    Loved,
    /// Thumbs up.
    Liked,
    /// Loved, thumbs up, or played often.
    Favorite,
    /// Release year between `from` and `to`.
    Year,
    /// Length in minutes between `from` and `to`.
    Length,
    /// The genre in `text`, of the song, album or artist.
    Genre,
    /// Words of the title, album or artist in `text`.
    Text,
    /// A sound described in `text`: styles, moods, tempo, key and voice.
    Describe,
    /// Sounds like the track, album or artist in `id`.
    Similar,
    /// The analyzed mood in `text`: relaxed, happy, sad, aggressive, party,
    /// acoustic, electronic or instrumental.
    Mood,
    /// The tempo in BPM, between `from` and `to`: that of steady beats, or of the
    /// file's tags.
    Tempo,
    /// The fields from here are for movies and series. A keyword in `text`.
    Keyword,
    /// Primary rating between `from` and `to`, 0 to 100.
    Rating,
    /// unwatched, in_progress or watched in `text`.
    Watched,
    /// 2160p, 1080p, 720p or sd in `text`.
    Resolution,
    /// dolby_vision, hdr, hdr10, hdr10_plus, hlg or sdr in `text`.
    Hdr,
    /// A language code in `text`.
    AudioLanguage,
    SubtitleLanguage,
    Country,
    Studio,
    Network,
    ContentRating,
    /// Any credit of the person in `id`.
    Person,
    /// The collection ID in `text`.
    Collection,
    /// Series status in `text`.
    Status,
    /// In My list.
    Saved,
    /// The first year of a decade in `text`.
    Decade,
    VideoCodec,
    AudioCodec,
    /// The person whose ID is in `text`, in one kind of credit.
    Director,
    Actor,
    Writer,
    Producer,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SmartRule {
    field: SmartField,
    /// Pick the songs that do not match.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// Several values, any of which is enough, in place of `text`. Only for the
    /// fields of movies and series that `view=facets` lists, and `watched`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    any: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct SmartRules {
    /// The titles to pick. Without it the rules pick songs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media: Option<SmartMedia>,
    #[serde(default, rename = "match")]
    matching: SmartMatch,
    #[serde(default)]
    rules: Vec<SmartRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sort: Option<SmartSort>,
    /// The most songs or titles to pick, up to 500. Songs default to 100;
    /// titles have no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
    /// Songs only: draw from several sources in shares, and keep the songs
    /// until a chosen day. The rules say which songs may take part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mix: Option<refreshing::Refreshing>,
}

/// One draw for a refreshing mix.
pub(super) struct Pick<'a> {
    pub source: &'a refreshing::Source,
    /// Says the order by chance.
    pub seed: &'a str,
    pub without: &'a [Uuid],
    pub most: usize,
}

/// What an unsaved mix or a fixed set of songs asks of the songs.
enum Only<'a> {
    Rules,
    Pick(Pick<'a>),
    /// These songs in this order, without the rules.
    These(&'a [Uuid]),
}

impl SmartRule {
    fn new(field: SmartField) -> Self {
        Self {
            field,
            not: false,
            days: None,
            from: None,
            to: None,
            text: None,
            any: Vec::new(),
            id: None,
        }
    }

    /// Whether the library filters have this field, for a title rule.
    fn filters(&self) -> bool {
        use SmartField::*;
        matches!(
            self.field,
            Genre
                | Watched
                | Resolution
                | Hdr
                | AudioLanguage
                | SubtitleLanguage
                | Country
                | Studio
                | Network
                | ContentRating
                | Collection
                | Status
                | Decade
                | VideoCodec
                | AudioCodec
                | Director
                | Actor
                | Writer
                | Producer
        )
    }

    /// The library filter behind a title rule.
    fn filter(&self) -> Result<Option<LibraryFilters>, ApiError> {
        if !self.filters() {
            return Ok(None);
        }
        let field = serde_json::to_value(self.field).map_err(ApiError::unavailable)?;
        let values: Vec<&str> = match &self.text {
            Some(text) => vec![text],
            None => self.any.iter().map(String::as_str).collect(),
        };
        let values = HashMap::from([(field.as_str().unwrap_or_default(), values)]);
        let json = serde_json::to_string(&values).map_err(ApiError::unavailable)?;
        LibraryFilters::parse(&json).map(Some)
    }

    fn valid(&self, titles: bool) -> bool {
        use SmartField::*;
        let shared = matches!(self.field, Added | Played | Year | Length | Genre | Text);
        let songs = matches!(
            self.field,
            Plays | Loved | Liked | Favorite | Describe | Similar | Mood | Tempo
        );
        if !shared && titles == songs {
            return false;
        }
        let days = self.days.is_some_and(|days| (1..=3650).contains(&days));
        let range = (self.from.is_some() || self.to.is_some())
            && [self.from, self.to]
                .into_iter()
                .flatten()
                .all(|n| (0..=100_000).contains(&n))
            && self.from.zip(self.to).is_none_or(|(from, to)| from <= to);
        let text = self
            .text
            .as_ref()
            .is_some_and(|text| !text.trim().is_empty() && text.len() <= 200);
        if titles && self.filters() {
            return self.text.is_some() == self.any.is_empty()
                && self.days.is_none()
                && self.from.is_none()
                && self.to.is_none()
                && self.id.is_none()
                && self.filter().is_ok();
        }
        let only = |days, range, text, id| {
            self.any.is_empty()
                && self.days.is_some() == days
                && (self.from.is_some() || self.to.is_some()) == range
                && self.text.is_some() == text
                && self.id.is_some() == id
        };
        match self.field {
            SmartField::Added | SmartField::Played => days && only(true, false, false, false),
            SmartField::Plays | SmartField::Year | SmartField::Length | SmartField::Tempo => {
                range && only(false, true, false, false)
            }
            SmartField::Rating => {
                range
                    && [self.from, self.to].into_iter().flatten().all(|n| n <= 100)
                    && only(false, true, false, false)
            }
            SmartField::Saved => only(false, false, false, false),
            SmartField::Person => only(false, false, false, true),
            SmartField::Keyword => text && only(false, false, true, false),
            SmartField::Genre => text && only(false, false, true, false),
            SmartField::Mood => {
                self.text.as_deref().is_some_and(sound::is_mood) && only(false, false, true, false)
            }
            SmartField::Loved | SmartField::Liked | SmartField::Favorite => {
                only(false, false, false, false)
            }
            SmartField::Text | SmartField::Describe => text && only(false, false, true, false),
            SmartField::Similar => only(false, false, false, true),
            // Library filters, checked above.
            _ => false,
        }
    }

    fn sound(&self) -> bool {
        matches!(self.field, SmartField::Describe | SmartField::Similar)
    }
}

impl SmartRules {
    /// The rules behind an automatic list.
    fn named(name: &str) -> Option<Self> {
        let list = |rules, sort| Self {
            media: None,
            matching: SmartMatch::All,
            rules,
            sort: Some(sort),
            limit: Some(DEFAULT_SONGS),
            mix: None,
        };
        Some(match name {
            "recently_added" => list(Vec::new(), SmartSort::Added),
            "recently_played" => list(
                vec![SmartRule {
                    days: Some(365),
                    ..SmartRule::new(SmartField::Played)
                }],
                SmartSort::Played,
            ),
            // Plexamp's Fresh: favorites that have not been heard for a while.
            "fresh" => list(
                vec![
                    SmartRule::new(SmartField::Favorite),
                    SmartRule {
                        not: true,
                        days: Some(FRESH_DAYS),
                        ..SmartRule::new(SmartField::Played)
                    },
                ],
                SmartSort::Random,
            ),
            _ => return None,
        })
    }

    pub(in crate::http) fn valid(&self) -> bool {
        let titles = self.titles_only();
        let sorted = match self.sort {
            Some(SmartSort::Closest) => {
                !titles && self.rules.iter().any(|rule| rule.sound() && !rule.not)
            }
            Some(SmartSort::Plays) => !titles,
            Some(SmartSort::Rating | SmartSort::Length) => titles,
            _ => true,
        };
        sorted
            && self
                .mix
                .as_ref()
                .is_none_or(|mix| !titles && self.sort.is_none() && mix.valid())
            && self.rules.len() <= MAX_RULES
            && self
                .limit
                .is_none_or(|limit| (1..=MAX_SONGS).contains(&limit))
            && self.rules.iter().all(|rule| rule.valid(titles))
    }

    /// Rules for a list of movies and series, not for a playlist.
    pub(in crate::http) fn titles_only(&self) -> bool {
        self.media.is_some()
    }

    /// The group whose copies a read merges, for a list of titles.
    pub(super) fn group(&self) -> Option<&'static str> {
        self.media.map(SmartMedia::group)
    }

    /// The order a list of titles is in.
    pub(super) fn title_sort(&self) -> &'static str {
        match self.sort {
            Some(SmartSort::Year) => "year",
            Some(SmartSort::Title) => "title",
            Some(SmartSort::Rating) => "rating",
            Some(SmartSort::Random) => "random",
            Some(SmartSort::Played) => "played",
            Some(SmartSort::Length) => "length",
            _ => "added",
        }
    }

    /// The rules of a request: a saved list, an automatic list or `rules`.
    pub(super) async fn of(pool: &PgPool, user: Uuid, f: &Browse) -> Result<Self, ApiError> {
        if let (Some(name), None) = (&f.list, &f.rules)
            && let Some(rules) = Self::saved(pool, user, name).await?
        {
            return Ok(rules);
        }
        Self::read(f)
    }

    /// The rules of a smart playlist or list that the account has. They look in
    /// the libraries and at the plays of who asks.
    async fn saved(pool: &PgPool, user: Uuid, name: &str) -> Result<Option<Self>, ApiError> {
        let kind = if name.starts_with("list-") {
            "list"
        } else {
            "playlist"
        };
        let Some(id) = crate::http::profile::named_id(name, kind) else {
            return Ok(None);
        };
        let rules: SqlJson<Self> = sqlx::query_scalar(concat!(
            "SELECT coalesce(l.rules||jsonb_build_object('mix',l.mix),l.rules) FROM lists l WHERE l.id=$1 AND l.type=$3 AND l.rules IS NOT NULL AND ",
            crate::rights::list_open!("$2")
        ))
        .bind(id)
        .bind(user)
        .bind(kind)
        .fetch_one(pool)
        .await?;
        Ok(Some(rules.0))
    }

    fn read(f: &Browse) -> Result<Self, ApiError> {
        let rules = match (&f.list, &f.rules) {
            (Some(name), None) => Self::named(name).ok_or_else(invalid)?,
            (None, Some(text)) if text.len() <= 8192 => {
                serde_json::from_str(text).map_err(|_| invalid())?
            }
            _ => return Err(invalid()),
        };
        if rules.valid() {
            Ok(rules)
        } else {
            Err(invalid())
        }
    }
}

/// One rule on a title row `b`. `words` are those of a `text` rule.
fn title_condition(
    sql: &mut QueryBuilder<Postgres>,
    user: Uuid,
    rule: &SmartRule,
    filter: Option<&LibraryFilters>,
    words: Vec<String>,
    streams: &str,
    hidden: &[Uuid],
) {
    // As for songs, `not` picks the titles without a value.
    sql.push(if rule.not {
        "NOT coalesce((true"
    } else {
        "coalesce((true"
    });
    let within = |sql: &mut QueryBuilder<Postgres>| {
        sql.push(" > now() - make_interval(days => ")
            .push_bind(rule.days.unwrap_or_default())
            .push(")");
    };
    let text = rule.text.as_deref().unwrap_or_default().trim();
    match rule.field {
        SmartField::Added => {
            sql.push(" AND (");
            home::arrival_key(sql, Direction::Desc, hidden);
            sql.push(")");
            within(sql);
        }
        SmartField::Played => {
            sql.push(" AND h.viewed");
            within(sql);
        }
        SmartField::Year => {
            sql.push(" AND ");
            between(sql, YEAR, rule);
        }
        SmartField::Rating => {
            sql.push(" AND ");
            between(sql, "b.rating", rule);
        }
        SmartField::Length => {
            sql.push(" AND ");
            between(sql, "(b.duration_ms/60000.0)", rule);
        }
        SmartField::Text if words.is_empty() => {
            sql.push(" AND false");
        }
        SmartField::Text => {
            sql.push(" AND b.search_terms LIKE ALL(")
                .push_bind(words)
                .push(")");
        }
        SmartField::Keyword => keyword_filter(sql, text),
        SmartField::Person => {
            sql.push(" AND EXISTS(SELECT FROM credits c WHERE c.entity_id=b.id AND c.person_id=")
                .push_bind(rule.id.unwrap_or_default())
                .push(")");
        }
        SmartField::Saved => {
            // A saved season or episode stands for its series.
            sql.push(" AND b.id IN (SELECT ")
                .push(saved::COVER)
                .push(
                    " FROM lists l JOIN list_items m ON m.list_id=l.id
                     JOIN entities b ON b.id=m.entity_id WHERE l.type='saved' AND l.account_id=",
                )
                .push_bind(user)
                .push(")");
        }
        _ => match filter {
            Some(filter) => filter.apply_with(sql, streams),
            None => {
                sql.push(" AND false");
            }
        },
    }
    sql.push("),false)");
}

impl SmartRules {
    /// The movies and series of a list, in order, each title once however many
    /// copies it has. With `words`, only those of the list that match them.
    pub(super) async fn titles(
        &self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        words: Vec<String>,
    ) -> Result<Vec<Uuid>, ApiError> {
        let group = self.group().ok_or_else(invalid)?;
        let kinds = kinds(Some(group))?;
        let mut filters = Vec::with_capacity(self.rules.len());
        let mut texts = Vec::with_capacity(self.rules.len());
        for rule in &self.rules {
            filters.push(rule.filter()?);
            texts.push(match rule.field {
                SmartField::Text => {
                    search_words(pool, rule.text.as_deref().unwrap_or_default())
                        .await?
                        .1
                }
                _ => Vec::new(),
            });
        }
        let sort = self.sort.unwrap_or(SmartSort::Added);
        let history = sort == SmartSort::Played
            || self
                .rules
                .iter()
                .any(|rule| matches!(rule.field, SmartField::Played | SmartField::Watched));
        let mut sql = QueryBuilder::new("");
        if history {
            start_history(&mut sql, user, libs, &kinds);
            sql.push(", ");
        } else {
            sql.push("WITH ");
        }
        let streams: Vec<String> = (0..filters.len()).map(|i| format!("streams_{i}")).collect();
        let certified = filters
            .iter()
            .flatten()
            .any(LibraryFilters::needs_certification);
        // `b` with the joins and scope that the rules read.
        let from = |sql: &mut QueryBuilder<Postgres>| {
            sql.push(" FROM entities b");
            if certified {
                sql.push(CONTENT_RATING);
            }
            if history {
                sql.push(" LEFT JOIN history h ON h.item_id=b.id");
            }
            scope(sql, libs, &kinds, copies);
        };
        // Every rule, or only those that need no files.
        let matching = |sql: &mut QueryBuilder<Postgres>, files: bool| {
            let each = self.rules.iter().zip(&filters).zip(&texts).zip(&streams);
            let mut first = true;
            for (((rule, filter), words), streams) in each {
                let filter = filter.as_ref();
                if !files && filter.is_some_and(LibraryFilters::needs_streams) {
                    continue;
                }
                sql.push(match (first, self.matching) {
                    (true, _) => " AND (",
                    (false, SmartMatch::Any) => " OR ",
                    (false, SmartMatch::All) => " AND ",
                });
                first = false;
                title_condition(
                    sql,
                    user,
                    rule,
                    filter,
                    words.clone(),
                    streams,
                    copies.hidden(),
                );
            }
            if !first {
                sql.push(")");
            }
        };
        if filters.iter().flatten().any(LibraryFilters::needs_streams) {
            // Reading the files of every episode is the slow part. When all
            // rules must match, read only those of titles that pass the others.
            sql.push("scoped AS MATERIALIZED (SELECT b.id,b.kind");
            from(&mut sql);
            if self.matching == SmartMatch::All {
                matching(&mut sql, false);
            }
            sql.push("), ");
            filters::scoped_files(&mut sql);
        }
        for (filter, name) in filters.iter().zip(&streams) {
            if let Some(filter) = filter.as_ref().filter(|f| f.needs_streams()) {
                filter.stream_cte(&mut sql, name);
            }
        }
        sql.push("found AS (SELECT b.id,");
        if words.is_empty() {
            sql.push("true");
        } else {
            sql.push("b.search_terms LIKE ALL(")
                .push_bind(words)
                .push(")");
        }
        sql.push(" AS hit,row_number() OVER (ORDER BY ");
        match sort {
            SmartSort::Title => {
                sql.push("b.sort_title");
            }
            SmartSort::Year => {
                sql.push(YEAR).push(" DESC NULLS LAST");
            }
            SmartSort::Rating => {
                sql.push("b.rating DESC NULLS LAST");
            }
            SmartSort::Length => {
                sql.push("b.duration_ms DESC NULLS LAST");
            }
            SmartSort::Played => {
                sql.push("h.viewed DESC NULLS LAST");
            }
            SmartSort::Random => {
                sql.push("hashtextextended(b.id::text||current_date::text,0)");
            }
            SmartSort::Added | SmartSort::Plays | SmartSort::Closest => {
                home::arrival_key(&mut sql, Direction::Desc, copies.hidden());
                sql.push(" DESC");
            }
        }
        // Ties go the way of the library view's order.
        sql.push(match sort {
            SmartSort::Title | SmartSort::Random => ",b.id",
            _ => ",b.id DESC",
        })
        .push(") AS place");
        from(&mut sql);
        matching(&mut sql, true);
        sql.push(") SELECT id,hit FROM found ORDER BY place");
        let mut tx = filters::transaction(pool).await?;
        let rows: Vec<(Uuid, bool)> = sql.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let hits: HashSet<Uuid> = rows
            .iter()
            .filter(|row| row.1)
            .map(|row| copies.primary(row.0))
            .collect();
        let mut ids: Vec<Uuid> = rows.into_iter().map(|row| row.0).collect();
        copies.unique(&mut ids);
        if let Some(limit) = self.limit {
            ids.truncate(limit as usize);
        }
        ids.retain(|id| hits.contains(id));
        Ok(ids)
    }
}

/// What a rule needs from elsewhere before the songs are read.
enum Found {
    Nothing,
    Words(Vec<String>),
    Songs(Vec<Uuid>),
}

fn between(sql: &mut QueryBuilder<Postgres>, value: &str, rule: &SmartRule) {
    sql.push(value)
        .push(" BETWEEN ")
        .push_bind(rule.from.unwrap_or(0))
        .push(" AND ")
        .push_bind(rule.to.unwrap_or(i32::MAX));
}

fn in_list(sql: &mut QueryBuilder<Postgres>, user: Uuid, kind: &'static str) {
    sql.push(
        "EXISTS (SELECT FROM lists l JOIN list_items m ON m.list_id=l.id
              WHERE m.entity_id=b.id AND l.type=",
    )
    .push_bind(kind)
    .push(" AND l.account_id=")
    .push_bind(user)
    .push(")");
}

/// Loved, thumbs up, or played often.
pub(super) fn favorite(sql: &mut QueryBuilder<Postgres>, user: Uuid) {
    in_list(sql, user, "loved");
    sql.push(" OR ");
    in_list(sql, user, "liked");
    sql.push(" OR h.play_count >= ").push_bind(FAVORITE_PLAYS);
}

fn condition(sql: &mut QueryBuilder<Postgres>, user: Uuid, rule: &SmartRule, found: Found) {
    // A missing value never matches, so `not` picks the songs without one.
    sql.push(if rule.not {
        "NOT coalesce("
    } else {
        "coalesce("
    });
    let recent = |sql: &mut QueryBuilder<Postgres>, column: &str| {
        sql.push(column)
            .push(" > now() - make_interval(days => ")
            .push_bind(rule.days.unwrap_or_default())
            .push(")");
    };
    match rule.field {
        SmartField::Added => recent(sql, "b.added_at"),
        SmartField::Played => recent(sql, "h.last_played_at"),
        SmartField::Plays => between(sql, "coalesce(h.play_count,0)", rule),
        SmartField::Loved => in_list(sql, user, "loved"),
        SmartField::Liked => in_list(sql, user, "liked"),
        SmartField::Favorite => favorite(sql, user),
        SmartField::Year => between(sql, song_sort("year").unwrap_or("b.year"), rule),
        SmartField::Length => between(sql, "(b.duration_ms/60000.0)", rule),
        SmartField::Genre => {
            sql.push(
                "b.id IN (WITH tagged AS (SELECT d.entity_id AS id FROM entities_details d
                    WHERE d.key='genre' AND octet_length(d.value)<=2500 AND d.value=heya_genre(",
            )
            .push_bind(rule.text.clone().unwrap_or_default().trim().to_owned())
            .push(
                ")) SELECT id FROM tagged
                  UNION SELECT s.id FROM tagged t JOIN entities s ON s.parent_id=t.id
                  UNION SELECT s.id FROM tagged t JOIN entities a ON a.parent_id=t.id
                      JOIN entities s ON s.parent_id=a.id)",
            );
        }
        SmartField::Text
        | SmartField::Describe
        | SmartField::Similar
        | SmartField::Mood
        | SmartField::Tempo => match found {
            Found::Words(words) => song_words(sql, "b", words),
            Found::Songs(ids) => {
                sql.push("b.id=ANY(").push_bind(ids).push(")");
            }
            Found::Nothing => {
                sql.push("false");
            }
        },
        // Title fields, which `valid` keeps out of song rules.
        _ => {
            sql.push("false");
        }
    }
    sql.push(",false)");
}

impl Page {
    pub(super) async fn smart_page(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let rules = match self.smart.take() {
            Some(rules) => rules,
            None => SmartRules::of(pool, user, f).await?,
        };
        if rules.titles_only() {
            let (_, words) = search_words(pool, &f.q).await?;
            let ids = rules.titles(pool, user, libs, &f.copies, words).await?;
            let limit = f.limit.unwrap_or(60).clamp(1, 100);
            let end = f.offset.saturating_add(limit);
            self.total = i64::try_from(ids.len()).ok();
            self.next_offset = (ids.len() > end as usize).then_some(end);
            self.put(
                "results",
                ids.into_iter()
                    .skip(f.offset as usize)
                    .take(limit as usize)
                    .collect(),
            );
            self.smart = Some(rules);
            return Ok(());
        }
        let songs = rules.songs(pool, user, libs, f).await?;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        let end = f.offset.saturating_add(limit);
        self.total = i64::try_from(songs.len()).ok();
        if f.offset == 0 {
            self.duration_ms = Some(songs.iter().filter_map(|(_, length)| *length).sum());
        }
        self.next_offset = (songs.len() > end as usize).then_some(end);
        self.put(
            "results",
            songs
                .iter()
                .skip(f.offset as usize)
                .take(limit as usize)
                .map(|(id, _)| *id)
                .collect(),
        );
        self.smart = Some(rules);
        Ok(())
    }
}

impl SmartRules {
    /// The songs that the rules pick, in their order, with the length of each.
    pub(super) async fn songs(
        &self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
        match &self.mix {
            Some(mix) => refreshing::songs(mix, self, pool, user, libs, f).await,
            None => self.find(pool, user, libs, f, Only::Rules).await,
        }
    }

    /// The most songs to pick.
    pub(super) fn most(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_SONGS) as usize
    }

    /// Whether a rule looks for remixes, live versions or the like by name.
    pub(super) fn asks_for_mixes(&self) -> bool {
        self.rules.iter().any(|rule| {
            rule.field == SmartField::Text
                && !rule.not
                && rule
                    .text
                    .as_deref()
                    .is_some_and(crate::http::sonic::same_song::asks_for_mixes)
        })
    }

    /// Songs of one source by chance, among those that the rules let through.
    pub(super) async fn pick(
        &self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        pick: Pick<'_>,
    ) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
        self.find(pool, user, libs, f, Only::Pick(pick)).await
    }

    /// Those of these songs that the account can play now, in their order.
    pub(super) async fn playable(
        &self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        songs: &[Uuid],
    ) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
        self.find(pool, user, libs, f, Only::These(songs)).await
    }

    async fn find(
        &self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        only: Only<'_>,
    ) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
        // A round that was drawn keeps its songs when a rule no longer fits.
        let none = Vec::new();
        let rules = match only {
            Only::These(_) => &none,
            _ => &self.rules,
        };
        let kept = f.list.is_some();
        let mut scores = HashMap::<Uuid, f32>::new();
        let mut found = Vec::with_capacity(rules.len());
        for rule in rules {
            let text = rule.text.as_deref().unwrap_or_default();
            let songs = match (rule.field, rule.id) {
                (SmartField::Text, _) => {
                    found.push(Found::Words(search_words(pool, text).await?.1));
                    continue;
                }
                (SmartField::Describe, _) => sonic::described(pool, user, text).await?,
                (SmartField::Similar, Some(id)) => {
                    match sonic::sounds_like(pool, user, id, SIMILAR_SONGS).await {
                        // A playlist outlives the song that one of its rules names.
                        Err(e) if kept && e.status() == StatusCode::NOT_FOUND => Vec::new(),
                        songs => songs?,
                    }
                }
                (SmartField::Mood | SmartField::Tempo, _) => {
                    let mood = (rule.field == SmartField::Mood).then_some(text);
                    let ids = sound::songs(pool, libs, &f.copies, mood, rule.from, rule.to).await?;
                    found.push(Found::Songs(ids));
                    continue;
                }
                _ => {
                    found.push(Found::Nothing);
                    continue;
                }
            };
            if !rule.not {
                for (id, score) in &songs {
                    *scores.entry(*id).or_default() += score;
                }
            }
            found.push(Found::Songs(songs.into_iter().map(|(id, _)| id).collect()));
        }
        let sort = self.sort.unwrap_or(if scores.is_empty() {
            SmartSort::Added
        } else {
            SmartSort::Closest
        });
        let words = match only {
            Only::Pick(_) => Vec::new(),
            _ => search_words(pool, &f.q).await?.1,
        };

        // The songs are sorted once and numbered only as they are taken.
        let mut sql = QueryBuilder::new(
            "SELECT s.id,s.duration_ms FROM (SELECT b.*,row_number() OVER () AS place FROM (
                SELECT b.id,b.duration_ms,b.parent_id,b.search_terms",
        );
        sql.push(
            " FROM entities b LEFT JOIN music_tracks t ON t.id=b.id
            LEFT JOIN entity_progress h ON h.entity_id=b.id AND h.account_id=",
        )
        .push_bind(user);
        if sort == SmartSort::Closest {
            let (ids, scores): (Vec<_>, Vec<_>) = scores.into_iter().unzip();
            sql.push(" LEFT JOIN unnest(")
                .push_bind(ids)
                .push("::uuid[],")
                .push_bind(scores)
                .push("::real[]) AS sound(id,score) ON sound.id=b.id");
        }
        let shunned = sonic::taste::shunned(pool, user).await?;
        let most = match &only {
            Only::Pick(pick) => pick.most,
            _ => self.most(),
        } as i64;
        let scope = |sql: &mut QueryBuilder<Postgres>| {
            sql.push(" WHERE b.available AND b.kind='track' AND b.library_id=ANY(")
                .push_bind(libs.to_vec())
                .push(") AND b.id NOT IN (SELECT unnest(")
                .push_bind(f.copies.hidden().to_vec())
                .push(")) AND b.id NOT IN (SELECT unnest(")
                .push_bind(shunned.clone())
                .push("))");
        };
        // Both checks stay checks of one row each, so that the songs keep their
        // order: a join could bring them in another, and the limit would take
        // other songs. OFFSET 0 and IS TRUE keep the planner from joining.
        let playable = |sql: &mut QueryBuilder<Postgres>| {
            sql.push(
                " EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
                   WHERE s.entity_id=b.id AND f.status='ok' OFFSET 0) AND (NOT ",
            );
            in_list(sql, user, "disliked");
            sql.push(") IS TRUE");
        };
        scope(&mut sql);
        if sort == SmartSort::Added && rules.is_empty() && matches!(only, Only::Rules) {
            // Sort only the songs of the hours that can reach the list.
            sql.push(
                " AND b.added_at>=coalesce((SELECT date_trunc('hour',min(q.added_at)) FROM (
                    SELECT b.added_at FROM entities b",
            );
            scope(&mut sql);
            sql.push(" AND");
            playable(&mut sql);
            sql.push(" ORDER BY b.added_at DESC LIMIT ")
                .push_bind(most)
                .push(") q),'-infinity')");
        }
        match &only {
            Only::Rules => {}
            Only::Pick(pick) => {
                sql.push(" AND ");
                pick.source.condition(&mut sql, user);
                sql.push(" AND b.id NOT IN (SELECT unnest(")
                    .push_bind(pick.without.to_vec())
                    .push("::uuid[]))");
            }
            Only::These(songs) => {
                sql.push(" AND b.id=ANY(")
                    .push_bind(songs.to_vec())
                    .push(")");
            }
        }
        if !rules.is_empty() {
            sql.push(" AND (");
            for (i, (rule, found)) in rules.iter().zip(found).enumerate() {
                if i > 0 {
                    sql.push(if self.matching == SmartMatch::Any {
                        " OR "
                    } else {
                        " AND "
                    });
                }
                condition(&mut sql, user, rule, found);
            }
            sql.push(")");
        }
        // OFFSET 0 sorts first. Then each song is checked until the list is full.
        sql.push(" ORDER BY ");
        match (&only, sort) {
            (Only::Pick(pick), _) => {
                sql.push("hashtextextended(b.id::text||")
                    .push_bind(pick.seed.to_owned())
                    .push(",0)");
            }
            (Only::These(songs), _) => {
                sql.push("array_position(")
                    .push_bind(songs.to_vec())
                    .push(",b.id)");
            }
            // A scan adds an album's songs moments apart.
            (_, SmartSort::Added) => {
                sql.push(
                    "date_trunc('hour',b.added_at) DESC,b.parent_id,t.disc_number,t.track_number",
                );
            }
            (_, SmartSort::Played) => {
                sql.push("h.last_played_at DESC NULLS LAST");
            }
            (_, SmartSort::Plays) => {
                sql.push("h.play_count DESC NULLS LAST");
            }
            (_, SmartSort::Title) => {
                sql.push("b.sort_title");
            }
            (_, SmartSort::Year) => {
                sql.push(song_sort("year").unwrap_or("b.year"))
                    .push(" DESC NULLS LAST");
            }
            (_, SmartSort::Random) => {
                sql.push("hashtextextended(b.id::text||current_date::text,0)");
            }
            (_, SmartSort::Closest) => {
                sql.push("sound.score DESC NULLS LAST");
            }
            // Title sorts, which `valid` keeps out of song rules.
            (_, SmartSort::Rating | SmartSort::Length) => {
                sql.push("b.title");
            }
        }
        sql.push(",b.id OFFSET 0) b WHERE");
        playable(&mut sql);
        sql.push(" LIMIT ").push_bind(most).push(") s");
        if !words.is_empty() {
            sql.push(" WHERE ");
            song_words(&mut sql, "s", words);
        }
        sql.push(" ORDER BY s.place");
        let mut tx = pool.begin().await?;
        let songs: Vec<(Uuid, Option<i64>)> = sql.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(songs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_take_exactly_the_values_of_their_field() {
        let read = |rules: &str| {
            SmartRules::read(&Browse {
                rules: Some(rules.into()),
                ..Browse::default()
            })
            .is_ok()
        };
        for good in [
            r#"{}"#,
            r#"{"match":"any","rules":[{"field":"loved"},{"field":"played","days":30,"not":true}]}"#,
            r#"{"rules":[{"field":"describe","text":"calm jazz under 100 bpm"}],"sort":"closest","limit":500}"#,
            r#"{"rules":[{"field":"year","from":1990,"to":1999}]}"#,
        ] {
            assert!(read(good), "{good}");
        }
        for bad in [
            r#"{"rules":[{"field":"loved","days":3}]}"#,
            r#"{"rules":[{"field":"played"}]}"#,
            r#"{"rules":[{"field":"year","from":2000,"to":1990}]}"#,
            r#"{"rules":[{"field":"genre","text":" "}]}"#,
            r#"{"rules":[{"field":"loved"}],"sort":"closest"}"#,
            r#"{"limit":501}"#,
            r#"{"rules":[{"field":"owner"}]}"#,
        ] {
            assert!(!read(bad), "{bad}");
        }
    }

    #[test]
    fn automatic_lists_are_valid_rules() {
        for name in ["recently_added", "recently_played", "fresh"] {
            assert!(
                SmartRules::named(name).is_some_and(|rules| rules.valid()),
                "{name}"
            );
        }
        assert!(SmartRules::named("other").is_none());
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    /// A list far longer than a rule may ask for, so that the planner would
    /// rather join than check song by song.
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_long_list_keeps_its_order() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("smart_order_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x');
             INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('artist','artist',NULL),('album','album','artist')) AS s(k,kind,parent);
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5('s'||n)::uuid,md5('l')::uuid,'s'||n,t,t,t,'track',md5('album')::uuid
               FROM generate_series(1,20000) n, LATERAL (SELECT lpad(n::text,5,'0') AS t) x;
             -- Every other song has a file.
             INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
               SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n::text,1,now(),'primary','s','ok'
               FROM generate_series(2,20000,2) n;
             INSERT INTO entity_files(entity_id,file_id)
               SELECT md5('s'||n)::uuid,md5('f'||n)::uuid FROM generate_series(2,20000,2) n;
             ANALYZE;",
        )
        .execute(&pool)
        .await?;
        let id =
            |name: &'static str| sqlx::query_scalar::<_, Uuid>("SELECT md5($1)::uuid").bind(name);
        let me = id("me").fetch_one(&pool).await?;
        let library = id("l").fetch_one(&pool).await?;
        let expected: Vec<Uuid> = sqlx::query_scalar(
            "SELECT md5('s'||n)::uuid FROM generate_series(2,10000,2) n ORDER BY n",
        )
        .fetch_all(&pool)
        .await?;
        for offset in [0, 2500, 4900] {
            let mut page = Page {
                smart: Some(SmartRules {
                    mix: None,
                    media: None,
                    matching: SmartMatch::All,
                    rules: Vec::new(),
                    sort: Some(SmartSort::Title),
                    limit: Some(5000),
                }),
                ..Page::default()
            };
            let asked = Browse {
                offset,
                limit: Some(100),
                ..Browse::default()
            };
            page.smart_page(&pool, me, &[library], &asked)
                .await
                .map_err(|_| anyhow::anyhow!("the list at {offset} failed"))?;
            let from = offset as usize;
            assert_eq!(page.total, Some(5000));
            assert_eq!(page.shelves["results"], expected[from..from + 100]);
        }
        Ok(())
    }
}
