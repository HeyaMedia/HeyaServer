//! How search text matches and ranks. Exact words first, then close spellings
//! when the exact words find little.
use super::*;
use std::collections::HashMap;

/// Exact-word results below this many also bring in close spellings.
const ENOUGH: usize = 3;
/// Close results start here, after every rank an exact-word result can have.
const CLOSE: i32 = 100;
/// The rank of a row that holds the words only outside its own title.
const ELSEWHERE: i32 = 6;

/// The characters `heya_search_loose` removes. Keep the two lists the same.
const PUNCTUATION: [char; 11] = ['-', '.', '\'', '’', '/', '‐', ':', ',', '!', '?', '*'];

pub(super) fn loose(text: &str) -> String {
    text.replace(PUNCTUATION, "")
}

fn escape(word: &str) -> String {
    word.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[derive(Clone)]
struct Word {
    text: String,
    /// Nothing is left without punctuation, as in "!!!". Match it as written.
    literal: bool,
}

impl Word {
    fn chars(&self) -> usize {
        self.text.chars().count()
    }

    /// One or two Latin letters are in almost every text. They match the start of a word.
    fn initial(&self) -> bool {
        self.text.is_ascii() && self.text.len() < 3
    }

    fn contains(&self) -> String {
        format!("%{}%", escape(&self.text))
    }

    /// The pattern for a name with a space before it.
    fn in_name(&self) -> String {
        if self.initial() {
            format!("% {}%", escape(&self.text))
        } else {
            self.contains()
        }
    }
}

#[derive(Clone)]
pub(super) struct Terms {
    words: Vec<Word>,
    /// The whole query as a title is compared with it: without a leading "the".
    phrase: String,
}

impl Terms {
    pub(super) async fn new(pool: &PgPool, query: &str) -> Result<Self, ApiError> {
        let folded: String = sqlx::query_scalar("SELECT heya_search_fold($1)")
            .bind(query)
            .fetch_one(pool)
            .await?;
        let mut words: Vec<Word> = folded
            .split_whitespace()
            .map(|word| {
                let text = loose(word);
                if text.is_empty() {
                    Word {
                        text: word.into(),
                        literal: true,
                    }
                } else {
                    Word {
                        text,
                        literal: false,
                    }
                }
            })
            .collect();
        // Punctuation alone, such as "&" or "--", is not a search.
        if words.iter().all(|w| w.literal && w.chars() < 3) {
            words.clear();
        }
        if words.len() > 24 {
            return Err(invalid());
        }
        let phrase = words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let phrase = phrase
            .strip_prefix("the ")
            .map_or(phrase.clone(), str::to_string);
        // The longest word narrows the index the most.
        words.sort_by_key(|w| std::cmp::Reverse(w.text.len()));
        Ok(Self { words, phrase })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Only one or two letters were typed. Those say something about a title,
    /// and nothing about the other indexed text.
    fn short(&self) -> bool {
        self.words.iter().all(|w| w.initial() && !w.literal)
    }

    /// The name in `expression` as it is ranked. Short queries have no
    /// punctuation to remove and read many rows, so they only drop the dots of
    /// names such as "E.T.".
    fn key(&self, sql: &mut QueryBuilder<Postgres>, expression: &str) {
        if self.short() {
            sql.push("replace(lower(")
                .push(expression)
                .push("),'.','')");
        } else {
            sql.push(folded(expression));
        }
    }

    /// The query is a single letter or digit.
    pub(super) fn one_letter(&self) -> bool {
        matches!(self.words.as_slice(), [word] if !word.literal && word.chars() == 1)
    }

    /// The query as [`Self::starting`] looks for it.
    fn start(&self) -> String {
        self.phrase.replace(' ', "")
    }

    pub(super) fn has_start(&self) -> bool {
        !self.start().is_empty()
    }

    /// Keep the rows whose title, without "the" and spaces, starts with the
    /// query: the ones `title_rank` puts in ranks 0 to 2. The expression is
    /// that of the rank and of the indexes `entities_search_start*`, which
    /// find the rows.
    pub(super) fn starting(&self, sql: &mut QueryBuilder<Postgres>, kinds: &[&str]) {
        // `IN` hashes the ids. `=ANY(ARRAY(...))` compares each row with every one.
        // The inner rows are `b` too, so that `key` names the stored title, which
        // the indexes hold.
        sql.push(" AND b.id IN (SELECT b.id FROM entities b WHERE b.available AND b.kind=ANY(")
            .push_bind(kinds.iter().map(|k| k.to_string()).collect::<Vec<_>>())
            .push(") AND heya_search_squashed(");
        self.key(sql, "b.display_title");
        sql.push(") LIKE ")
            .push_bind(format!("{}%", escape(&self.start())));
        // A name in another script ranks as a title does. Its start is indexed
        // too. The other conditions keep to the kinds and what is available.
        if !self.short() {
            sql.push(
                " UNION ALL SELECT n.entity_id FROM entity_fields n WHERE n.field_type='name' AND heya_search_squashed(",
            )
            .push("n.search_name) LIKE ")
            .push_bind(format!("{}%", escape(&self.start())));
        }
        sql.push(")");
    }

    /// True when the row `b` holds every word.
    pub(super) fn matches(&self, sql: &mut QueryBuilder<Postgres>) {
        sql.push("(");
        for (i, word) in self.words.iter().enumerate() {
            if i > 0 {
                sql.push(" AND ");
            }
            if self.short() {
                sql.push("(' '||");
                self.key(sql, "b.display_title");
                sql.push(") LIKE ").push_bind(word.in_name());
            } else {
                self.word_matches(sql, word);
            }
        }
        sql.push(")");
    }

    fn word_matches(&self, sql: &mut QueryBuilder<Postgres>, word: &Word) {
        if word.initial() && !word.literal {
            let text = escape(&word.text);
            sql.push("(b.search_terms LIKE ")
                .push_bind(format!("{text}%"))
                .push(" OR b.search_terms LIKE ")
                .push_bind(format!("% {text}%"))
                .push(")");
        } else if word.literal || word.chars() < 3 {
            sql.push("b.search_terms LIKE ").push_bind(word.contains());
        } else {
            sql.push("b.search_loose LIKE ").push_bind(word.contains());
        }
    }

    /// True when a word of the text starts with each Latin word. A word found
    /// only inside another, as "pice" in "spice", says little.
    fn starts_words(&self, sql: &mut QueryBuilder<Postgres>, column: &str) {
        for word in self
            .words
            .iter()
            .filter(|w| !w.literal && w.text.is_ascii())
        {
            sql.push(" AND (' '||")
                .push(column)
                .push(") LIKE ")
                .push_bind(format!("% {}%", escape(&word.text)));
        }
    }

    /// True when the folded name in `expression` holds every word.
    pub(super) fn name_matches(&self, sql: &mut QueryBuilder<Postgres>, expression: &str) {
        let patterns: Vec<String> = self.words.iter().map(Word::in_name).collect();
        sql.push("(' '||")
            .push(folded(expression))
            .push(") LIKE ALL(")
            .push_bind(patterns)
            .push(")");
    }

    /// People are too many to match one or two letters inside a name.
    /// Those match a whole word of the name.
    pub(super) fn person_matches(&self, sql: &mut QueryBuilder<Postgres>) {
        sql.push("(");
        for (i, word) in self.words.iter().enumerate() {
            if i > 0 {
                sql.push(" AND ");
            }
            if word.initial() {
                let text = escape(&word.text);
                sql.push("(lower(p.name) LIKE ANY(")
                    .push_bind(vec![
                        text.clone(),
                        format!("{text} %"),
                        format!("% {text}"),
                        format!("% {text} %"),
                    ])
                    .push("))");
            } else if word.literal {
                sql.push("lower(p.name) LIKE ").push_bind(word.contains());
            } else if word.chars() < 3 {
                sql.push("lower(p.name) LIKE normalize(")
                    .push_bind(word.contains())
                    .push(",NFC)");
            } else {
                sql.push("p.search_name LIKE ").push_bind(word.contains());
            }
        }
        sql.push(")");
    }

    /// The rank of a title that is exactly the query, without spaces or a leading "the".
    pub(super) fn exact(&self, sql: &mut QueryBuilder<Postgres>, expression: &str) {
        sql.push("(SELECT replace(CASE WHEN starts_with(x.t,'the ') THEN substr(x.t,5) ELSE x.t END,' ','')
                FROM (SELECT ");
        self.key(sql, expression);
        // OFFSET 0 keeps the key from being computed again at each use.
        sql.push(" AS t OFFSET 0) x)=")
            .push_bind(self.phrase.replace(' ', ""));
    }

    /// How well a title fits, best first: the query itself (0), starts with the
    /// query (1, 2 inside a word), has every word (3, 4 inside words).
    /// `rest` ranks a title that has none of these.
    pub(super) fn title_rank(
        &self,
        sql: &mut QueryBuilder<Postgres>,
        expression: &str,
        rest: impl FnOnce(&mut QueryBuilder<Postgres>),
    ) {
        let whole: Vec<String> = self
            .words
            .iter()
            .map(|w| format!("% {} %", escape(&w.text)))
            .collect();
        // Against the title with a space before it, so one or two letters start a word.
        let parts: Vec<String> = self.words.iter().map(Word::in_name).collect();
        let squashed = self.phrase.replace(' ', "");
        sql.push("(SELECT CASE WHEN k.s=")
            .push_bind(squashed.clone())
            .push(" THEN 0 WHEN starts_with(k.t||' ',")
            .push_bind(format!("{} ", self.phrase))
            .push(") THEN 1 WHEN starts_with(k.s,")
            .push_bind(squashed)
            .push(") THEN 2 WHEN (' '||k.t||' ') LIKE ALL(")
            .push_bind(whole)
            .push(") THEN 3 WHEN (' '||k.t) LIKE ALL(")
            .push_bind(parts)
            .push(") THEN 4 ELSE ");
        rest(sql);
        sql.push(
            " END FROM (SELECT CASE WHEN starts_with(x.t,'the ') THEN substr(x.t,5) ELSE x.t END AS t,
                heya_search_squashed(x.t) AS s
                FROM (SELECT ",
        );
        self.key(sql, expression);
        sql.push(" AS t OFFSET 0) x OFFSET 0) k)");
    }

    /// The rank of the row `b`: its title or a name of it in another script,
    /// then whole words elsewhere in its indexed text (artist, series, other
    /// titles), then parts of words.
    pub(super) fn media_rank(&self, sql: &mut QueryBuilder<Postgres>) {
        self.title_rank(sql, "b.display_title", |sql| {
            // One or two letters already match only the start of a word.
            if self.words.iter().all(Word::initial) {
                sql.push(ELSEWHERE.to_string());
                return;
            }
            let whole: Vec<String> = self
                .words
                .iter()
                .map(|w| format!("% {} %", escape(&w.text)))
                .collect();
            sql.push("least((SELECT min(");
            self.title_rank(sql, "n.search_name", |sql| {
                sql.push(ELSEWHERE.to_string());
            });
            sql.push(") FROM entity_fields n WHERE n.field_type='name' AND n.entity_id=b.id),CASE WHEN (' '||b.search_loose||' ') LIKE ALL(")
                .push_bind(whole)
                .push(") THEN 5 ELSE ")
                .push(ELSEWHERE.to_string())
                .push(" END)");
        });
    }
}

/// A name as it is compared. Titles and people have theirs stored.
fn folded(expression: &str) -> String {
    match expression {
        "b.display_title" => "b.search_title".into(),
        "p.name" => "p.search_name".into(),
        "n.search_name" => "n.search_name".into(),
        other => format!("heya_search_title({other})"),
    }
}

/// Rows that are close to the query but do not hold every word, with their ranks.
#[derive(Default)]
pub(super) struct Close {
    pub(super) ids: Vec<Uuid>,
    pub(super) ranks: Vec<i32>,
    pub(super) people: Vec<Uuid>,
    pub(super) people_ranks: Vec<i32>,
    /// The exact words found no title, episode, track or person.
    pub(super) only: bool,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    parent_id: Option<Uuid>,
    kind: String,
    title: String,
    terms: String,
}

/// Look for close spellings when the exact words find little. The answer does
/// not depend on the group or page, so every page of a search agrees.
pub(super) async fn close(
    pool: &PgPool,
    libs: &[Uuid],
    request: &Browse,
    terms: &Terms,
) -> sqlx::Result<Close> {
    // A short word has too few letters to have a recognisable misspelling.
    let long: Vec<usize> = (0..terms.words.len())
        .filter(|&i| !terms.words[i].literal && terms.words[i].chars() >= 4)
        .collect();
    if long.is_empty() || libs.is_empty() {
        return Ok(Close::default());
    }
    let mut tx = planned(pool).await?;
    // With the LIMIT in sight the planner reads rows until enough match, which
    // for a rare word is the whole table. MATERIALIZED keeps it on the index.
    let mut sql = QueryBuilder::new(
        "WITH hits AS MATERIALIZED (SELECT b.search_loose AS terms FROM entities b
            WHERE b.available AND b.kind<>'season' AND b.library_id=ANY(",
    );
    sql.push_bind(libs).push(") AND ");
    terms.matches(&mut sql);
    restrict(&mut sql, request);
    sql.push(request.copies.age_condition("b"));
    sql.push(") SELECT (SELECT count(*) FROM (SELECT FROM hits h WHERE true");
    terms.starts_words(&mut sql, "h.terms");
    sql.push(" LIMIT ")
        .push(ENOUGH.to_string())
        .push(") s),EXISTS(SELECT FROM hits)");
    let (titles, any_title): (i64, bool) = sql.build_query_as().fetch_one(&mut *tx).await?;
    if titles >= ENOUGH as i64 {
        return Ok(Close::default());
    }
    let mut sql = QueryBuilder::new(
        "WITH hits AS MATERIALIZED (SELECT p.search_name AS name FROM people p WHERE ",
    );
    terms.person_matches(&mut sql);
    sql.push(
        " AND EXISTS(SELECT FROM item_credits c JOIN entities b ON b.id=c.entity_id AND c.credit_type='person'
            WHERE c.person_id=p.id AND b.available AND b.library_id=ANY(",
    )
    .push_bind(libs)
    .push(")");
    restrict(&mut sql, request);
    sql.push(request.copies.age_condition("b"));
    sql.push(")) SELECT (SELECT count(*) FROM (SELECT FROM hits h WHERE true");
    terms.starts_words(&mut sql, "h.name");
    sql.push(" LIMIT ")
        .push(ENOUGH.to_string())
        .push(") s),EXISTS(SELECT FROM hits)");
    let (names, any_name): (i64, bool) = sql.build_query_as().fetch_one(&mut *tx).await?;
    if titles + names >= ENOUGH as i64 {
        return Ok(Close::default());
    }
    tx.commit().await?;
    let (candidates, people) = futures_util::future::try_join(
        close_entities(pool, libs, terms, &long),
        close_names(pool, terms, &long),
    )
    .await?;

    let mut entities: HashMap<Uuid, i32> = HashMap::new();
    for row in candidates {
        let Some(score) = terms.score(&row.title, &row.terms) else {
            continue;
        };
        // A close album also finds its artist.
        let artist = row.parent_id.filter(|_| row.kind == "album");
        for (id, score) in std::iter::once((row.id, score)).chain(artist.map(|a| (a, score + 4))) {
            let best = entities.entry(id).or_insert(score);
            *best = (*best).min(score);
        }
    }
    let (ids, ranks) = best(entities.into_iter().collect(), 100);
    let people = people
        .into_iter()
        .filter_map(|(id, name)| terms.score(&name, "").map(|score| (id, score)))
        .collect();
    let (people, people_ranks) = best(people, 30);
    Ok(Close {
        only: !any_title && !any_name && (!ids.is_empty() || !people.is_empty()),
        ids,
        ranks,
        people,
        people_ranks,
    })
}

/// A read transaction in which `<%` finds words that are this alike.
async fn alike(pool: &PgPool) -> sqlx::Result<sqlx::Transaction<'static, Postgres>> {
    let mut tx = planned(pool).await?;
    // "matirx" and "matrix" are 0.43 alike. A lower limit reads far more rows.
    sqlx::query("SET LOCAL pg_trgm.word_similarity_threshold=0.4")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// The word with each pair of neighbouring letters swapped. Trigrams rarely
/// tie such a typo to the word it came from, as in "freiren".
fn swaps(word: &str) -> Vec<String> {
    let letters: Vec<char> = word.chars().collect();
    (1..letters.len())
        .map(|i| {
            let mut swapped = letters.clone();
            swapped.swap(i - 1, i);
            format!("%{}%", escape(&swapped.into_iter().collect::<String>()))
        })
        .collect()
}

/// Push "any of the longer words is like a word of the name in `expression`".
fn any_alike(sql: &mut QueryBuilder<Postgres>, terms: &Terms, long: &[usize], expression: &str) {
    sql.push("(");
    for (n, &i) in long.iter().enumerate() {
        if n > 0 {
            sql.push(" OR ");
        }
        sql.push_bind(terms.words[i].text.clone())
            .push(" OPERATOR(public.<%) ")
            .push(folded(expression));
    }
    sql.push(" OR ")
        .push(folded(expression))
        .push(" LIKE ANY(")
        .push_bind(
            long.iter()
                .flat_map(|&i| swaps(&terms.words[i].text))
                .collect::<Vec<_>>(),
        )
        .push("))");
}

async fn close_entities(
    pool: &PgPool,
    libs: &[Uuid],
    terms: &Terms,
    long: &[usize],
) -> sqlx::Result<Vec<Candidate>> {
    const CANDIDATE: &str = "SELECT b.id,b.parent_id,b.kind,b.search_title AS title,
        b.search_loose AS terms FROM entities b
        WHERE b.available AND b.kind<>'season' AND b.library_id=ANY(";
    let mut tx = alike(pool).await?;
    // Titles that look like one of the longer words.
    let mut sql = QueryBuilder::new("WITH hits AS MATERIALIZED (");
    sql.push(CANDIDATE).push_bind(libs.to_vec()).push(") AND ");
    any_alike(&mut sql, terms, long, "b.display_title");
    sql.push(") SELECT * FROM hits LIMIT 5000");
    let mut candidates: Vec<Candidate> = sql.build_query_as().fetch_all(&mut *tx).await?;
    // Another title, the artist or the series can hold the misspelled word.
    // Find those by the other words.
    if terms.words.len() > 1 {
        for &skip in long {
            let mut sql = QueryBuilder::new("WITH hits AS MATERIALIZED (");
            sql.push(CANDIDATE).push_bind(libs.to_vec()).push(")");
            for (i, word) in terms.words.iter().enumerate() {
                if i != skip {
                    sql.push(" AND ");
                    terms.word_matches(&mut sql, word);
                }
            }
            sql.push(") SELECT * FROM hits LIMIT 500");
            candidates.extend(
                sql.build_query_as::<Candidate>()
                    .fetch_all(&mut *tx)
                    .await?,
            );
        }
    }
    tx.commit().await?;
    Ok(candidates)
}

async fn close_names(
    pool: &PgPool,
    terms: &Terms,
    long: &[usize],
) -> sqlx::Result<Vec<(Uuid, String)>> {
    let mut tx = alike(pool).await?;
    let mut sql = QueryBuilder::new("SELECT p.id,p.search_name FROM people p WHERE ");
    any_alike(&mut sql, terms, long, "p.name");
    sql.push(" LIMIT 5000");
    let people = sql.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(people)
}

/// The nearest rows. Rows much further away than the nearest one are noise.
fn best(mut rows: Vec<(Uuid, i32)>, limit: usize) -> (Vec<Uuid>, Vec<i32>) {
    rows.sort_by_key(|&(id, score)| (score, id));
    let furthest = rows.first().map_or(0, |&(_, score)| score + 27);
    rows.into_iter()
        .take_while(|&(_, score)| score <= furthest)
        .take(limit)
        .map(|(id, score)| (id, CLOSE + score))
        .unzip()
}

impl Terms {
    /// How far a row is from the query. Nothing when a word is not close to it,
    /// or when the row holds every word and needs no close spelling.
    /// A word found in the title counts less than one found elsewhere.
    fn score(&self, title: &str, terms: &str) -> Option<i32> {
        let mut misspelled = false;
        let score = self.words.iter().try_fold(0, |total, word| {
            let has = |text: &str| {
                if word.initial() {
                    text.split_whitespace().any(|w| w.starts_with(&word.text))
                } else {
                    text.contains(&word.text)
                }
            };
            if has(title) {
                return Some(total);
            }
            if has(terms) {
                return Some(total + 1);
            }
            misspelled = true;
            // One wrong letter in a word of four or five, two in a longer one.
            let allowed = match word.chars() {
                0..4 => return None,
                4..6 => 1,
                _ => 2,
            };
            let wanted: Vec<char> = word.text.chars().collect();
            let near = |text: &str| {
                text.split_whitespace()
                    // Most words differ from the first letter on. Skip them
                    // before the costlier comparison.
                    .filter(|other| other.chars().take(2).any(|c| wanted[..2].contains(&c)))
                    .filter_map(|other| distance(&wanted, other, allowed))
                    .min()
            };
            let cost = match near(title) {
                Some(edits) => edits * 4,
                None => near(terms)? * 4 + 2,
            };
            Some(total + cost)
        });
        // Of two titles as close, the one with fewer other words is meant.
        let extra = title
            .split_whitespace()
            .count()
            .saturating_sub(self.words.len());
        score
            .filter(|_| misspelled)
            .map(|total| total * 4 + extra.min(3) as i32)
    }
}

/// Letters added, removed, changed or swapped to turn `word` into `other`, or
/// into its beginning while the word is still being typed. At most `allowed`.
fn distance(word: &[char], other: &str, allowed: i32) -> Option<i32> {
    let length = other.chars().count();
    if length + (allowed as usize) < word.len() {
        return None;
    }
    let other: Vec<char> = other.chars().take(word.len() + allowed as usize).collect();
    let mut before = vec![0; other.len() + 1];
    let mut previous: Vec<i32> = (0..=other.len() as i32).collect();
    let mut row = previous.clone();
    for i in 1..=word.len() {
        row[0] = i as i32;
        for j in 1..=other.len() {
            let change = i32::from(word[i - 1] != other[j - 1]);
            let mut cost = (previous[j] + 1)
                .min(row[j - 1] + 1)
                .min(previous[j - 1] + change);
            if i > 1 && j > 1 && word[i - 1] == other[j - 2] && word[i - 2] == other[j - 1] {
                cost = cost.min(before[j - 2] + 1);
            }
            row[j] = cost;
        }
        if row.iter().all(|&cost| cost > allowed) {
            return None;
        }
        std::mem::swap(&mut before, &mut previous);
        std::mem::swap(&mut previous, &mut row);
    }
    // `previous` now holds the last row.
    let whole = (length == other.len()).then(|| previous[other.len()]);
    // A beginning costs one more, and only a longer word can show what was meant.
    let beginning = (word.len() >= 5)
        .then(|| previous.iter().min().map(|&cost| cost + 1))
        .flatten();
    whole
        .into_iter()
        .chain(beginning)
        .min()
        .filter(|&cost| cost <= allowed)
}

/// A read transaction for search queries. Compiling a short query takes longer
/// than running it, and the plan depends on the words searched for.
pub(super) async fn planned(pool: &PgPool) -> sqlx::Result<sqlx::Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('jit','off',true),set_config('plan_cache_mode','force_custom_plan',true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(word: &str, other: &str) -> Option<i32> {
        distance(&word.chars().collect::<Vec<_>>(), other, 2)
    }

    #[test]
    fn starting_titles_are_looked_up_as_the_indexes_hold_them() {
        for (word, expression) in [
            ("gamma", "heya_search_squashed(b.search_title)"),
            (
                "g",
                "heya_search_squashed(replace(lower(b.display_title),'.',''))",
            ),
        ] {
            let terms = Terms {
                words: vec![Word {
                    text: word.into(),
                    literal: false,
                }],
                phrase: word.into(),
            };
            let mut sql = QueryBuilder::new("");
            terms.starting(&mut sql, &["track"]);
            assert!(
                sql.sql().as_str().contains(expression),
                "{}",
                sql.sql().as_str()
            );
        }
    }

    #[test]
    fn close_spellings_count_swapped_missing_and_wrong_letters() {
        assert_eq!(near("freiren", "frieren"), Some(1));
        assert_eq!(near("braking", "breaking"), Some(1));
        assert_eq!(near("thorns", "thrones"), Some(2));
        assert_eq!(near("intersteller", "interstellar"), Some(1));
        assert_eq!(near("interstela", "interstellar"), Some(2));
        assert_eq!(near("matrix", "frieren"), None);
    }
}
