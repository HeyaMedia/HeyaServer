//! Smart playlists: songs picked by rules each time they are read. The three
//! automatic lists are rules too, so a client can show and change any of them.
use super::*;
use crate::http::sonic;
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
    /// Newest in the library first, albums kept together.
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
    /// The tempo in the file's tags, in BPM between `from` and `to`.
    Tempo,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct SmartRules {
    #[serde(default, rename = "match")]
    matching: SmartMatch,
    #[serde(default)]
    rules: Vec<SmartRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sort: Option<SmartSort>,
    /// The most songs to pick, up to 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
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
            id: None,
        }
    }

    fn valid(&self) -> bool {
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
        let only = |days, range, text, id| {
            self.days.is_some() == days
                && (self.from.is_some() || self.to.is_some()) == range
                && self.text.is_some() == text
                && self.id.is_some() == id
        };
        match self.field {
            SmartField::Added | SmartField::Played => days && only(true, false, false, false),
            SmartField::Plays | SmartField::Year | SmartField::Length | SmartField::Tempo => {
                range && only(false, true, false, false)
            }
            SmartField::Mood => {
                self.text.as_deref().is_some_and(sound::is_mood) && only(false, false, true, false)
            }
            SmartField::Loved | SmartField::Liked | SmartField::Favorite => {
                only(false, false, false, false)
            }
            SmartField::Genre | SmartField::Text | SmartField::Describe => {
                text && only(false, false, true, false)
            }
            SmartField::Similar => only(false, false, false, true),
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
            matching: SmartMatch::All,
            rules,
            sort: Some(sort),
            limit: Some(DEFAULT_SONGS),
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
        self.rules.len() <= MAX_RULES
            && self
                .limit
                .is_none_or(|limit| (1..=MAX_SONGS).contains(&limit))
            && self.rules.iter().all(SmartRule::valid)
            && (self.sort != Some(SmartSort::Closest)
                || self.rules.iter().any(|rule| rule.sound() && !rule.not))
    }

    /// The rules of a smart playlist, which its account alone can read.
    async fn saved(pool: &PgPool, user: Uuid, name: &str) -> Result<Option<Self>, ApiError> {
        let Some(id) = crate::http::profile::named_id(name, "playlist") else {
            return Ok(None);
        };
        let rules: SqlJson<Self> = sqlx::query_scalar(
            "SELECT rules FROM lists
             WHERE id=$1 AND account_id=$2 AND type='playlist' AND rules IS NOT NULL",
        )
        .bind(id)
        .bind(user)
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
        SmartField::Favorite => {
            in_list(sql, user, "loved");
            sql.push(" OR ");
            in_list(sql, user, "liked");
            sql.push(" OR h.play_count >= ").push_bind(FAVORITE_PLAYS);
        }
        SmartField::Year => between(sql, song_sort("year").unwrap_or("b.year"), rule),
        SmartField::Length => between(sql, "(b.duration_ms/60000.0)", rule),
        SmartField::Genre => {
            sql.push(
                "EXISTS (SELECT FROM entities_details d WHERE d.entity_id IN (b.id,b.parent_id,
                    (SELECT album.parent_id FROM entities album WHERE album.id=b.parent_id))
                 AND d.key='genre' AND octet_length(d.value)<=2500 AND lower(d.value)=lower(",
            )
            .push_bind(rule.text.clone().unwrap_or_default().trim().to_owned())
            .push("))");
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
        let saved = match (&f.list, &f.rules) {
            (Some(name), None) => SmartRules::saved(pool, user, name).await?,
            _ => None,
        };
        let kept = saved.is_some();
        let rules = match saved {
            Some(rules) => rules,
            None => SmartRules::read(f)?,
        };
        let mut scores = HashMap::<Uuid, f32>::new();
        let mut found = Vec::with_capacity(rules.rules.len());
        for rule in &rules.rules {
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
        let sort = rules.sort.unwrap_or(if scores.is_empty() {
            SmartSort::Added
        } else {
            SmartSort::Closest
        });
        let (_, words) = search_words(pool, &f.q).await?;

        let mut sql = QueryBuilder::new(
            "SELECT s.id,s.duration_ms FROM (SELECT b.id,b.duration_ms,b.parent_id,b.search_terms,
                row_number() OVER (ORDER BY ",
        );
        match sort {
            // A scan adds an album's songs moments apart.
            SmartSort::Added => {
                sql.push(
                    "date_trunc('hour',b.added_at) DESC,b.parent_id,t.disc_number,t.track_number",
                );
            }
            SmartSort::Played => {
                sql.push("h.last_played_at DESC NULLS LAST");
            }
            SmartSort::Plays => {
                sql.push("h.play_count DESC NULLS LAST");
            }
            SmartSort::Title => {
                sql.push("b.sort_title");
            }
            SmartSort::Year => {
                sql.push(song_sort("year").unwrap_or("b.year"))
                    .push(" DESC NULLS LAST");
            }
            SmartSort::Random => {
                sql.push("hashtextextended(b.id::text||current_date::text,0)");
            }
            SmartSort::Closest => {
                sql.push("sound.score DESC NULLS LAST");
            }
        }
        sql.push(
            ",b.id) AS place FROM entities b LEFT JOIN music_tracks t ON t.id=b.id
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
        sql.push(" WHERE b.available AND b.kind='track' AND b.library_id=ANY(")
            .push_bind(libs.to_vec())
            .push(") AND b.id<>ALL(")
            .push_bind(f.copies.hidden().to_vec())
            .push(
                ") AND EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
                   WHERE s.entity_id=b.id AND f.status='ok') AND NOT ",
            );
        in_list(&mut sql, user, "disliked");
        sql.push(" AND b.id<>ALL(")
            .push_bind(sonic::taste::shunned(pool, user).await?)
            .push(")");
        if !rules.rules.is_empty() {
            sql.push(" AND (");
            for (i, (rule, found)) in rules.rules.iter().zip(found).enumerate() {
                if i > 0 {
                    sql.push(if rules.matching == SmartMatch::Any {
                        " OR "
                    } else {
                        " AND "
                    });
                }
                condition(&mut sql, user, rule, found);
            }
            sql.push(")");
        }
        sql.push(" ORDER BY place LIMIT ")
            .push_bind(i64::from(rules.limit.unwrap_or(DEFAULT_SONGS)))
            .push(") s");
        if !words.is_empty() {
            sql.push(" WHERE ");
            song_words(&mut sql, "s", words);
        }
        sql.push(" ORDER BY s.place");
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL statement_timeout='10s'")
            .execute(&mut *tx)
            .await?;
        let songs: Vec<(Uuid, Option<i64>)> = sql.build_query_as().fetch_all(&mut *tx).await?;
        tx.commit().await?;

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
