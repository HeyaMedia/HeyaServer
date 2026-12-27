//! "What was that film with …?" The model names titles for a description, and
//! Heya says which of them the account can open. Only the description is sent.
use std::collections::HashSet;

use aide::axum::{ApiRouter, routing::post_with};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Shaped, Task, account, ask_shaped, refused};
use crate::{
    http::{
        ApiError,
        admin::errors,
        client::{Session, protected},
    },
    rights::Age,
};

/// The most characters of a description.
const LONGEST: usize = 1_000;
const MOST: usize = 8;

const INSTRUCTIONS: &str = "A person tries to remember a film or a show. \
Name the ones that fit the description, the most likely first, at most eight, and only real ones. \
One is enough when you are sure. Return an empty list when nothing fits.\n\
title is the usual English title, original_title the one in its own language, \
and year the year of the first release.\n\
why says in one short sentence what fits the description, in the language of the description. \
Do not tell how it ends.";

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/assistant/titles",
        post_with(find, |op| {
            let op = protected(op)
                .id("findTitles")
                .tag("Assistant")
                .summary("Find films and shows from a vague description")
                .description("It can take some seconds. Ending the request stops it. An account with an age limit gets only what the limit lets through.")
                .response::<200, Json<Titles>>();
            let op = errors::<400>(op, &["invalid_input"]);
            let op = errors::<403>(op, account::REFUSED);
            errors::<409>(op, account::TROUBLES)
        }),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TitleDescription")]
struct Described {
    /// In any language, at most 1,000 characters.
    description: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "FoundTitles")]
struct Titles {
    /// Those that the account can open come first. Empty when nothing fits.
    titles: Vec<Title>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[schemars(rename = "FoundTitle")]
struct Title {
    /// `film` or `show`.
    kind: &'static str,
    /// The item in the library. Null for a title that is not there.
    id: Option<Uuid>,
    title: String,
    year: Option<i32>,
    /// What fits the description. Written by the model.
    why: String,
}

#[derive(Deserialize)]
struct Guesses {
    titles: Vec<Guess>,
}

#[derive(Deserialize)]
struct Guess {
    film: bool,
    title: String,
    original_title: String,
    year: i32,
    why: String,
}

/// An item with the title and about the year of a guess, the best first.
#[derive(sqlx::FromRow)]
struct Held {
    /// The number of the guess, from 1.
    n: i64,
    id: Uuid,
    title: String,
    year: Option<i32>,
    min_age: Option<i16>,
    open: bool,
}

async fn find(
    session: Session,
    State(pool): State<PgPool>,
    Json(data): Json<Described>,
) -> Result<Json<Titles>, ApiError> {
    let description = data.description.trim();
    if description.is_empty() || description.chars().count() > LONGEST {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_input",
        ));
    }
    let (settings, _) = account::may_ask(&pool, &session, Task::Titles).await?;
    let text = json!({"type": "string"});
    let shape = json!({"type": "object", "additionalProperties": false, "required": ["titles"],
        "properties": {"titles": {"type": "array", "items": {
            "type": "object", "additionalProperties": false,
            "required": ["film", "title", "original_title", "year", "why"],
            "properties": {"film": {"type": "boolean"}, "title": text, "original_title": text,
                "year": {"type": "integer"}, "why": text}}}}});
    let question = Shaped {
        task: Task::Titles,
        instructions: INSTRUCTIONS,
        text: description,
        shape: &shape,
        most: 3_000,
    };
    let mut guesses: Guesses = ask_shaped(&pool, &settings, question)
        .await
        .map_err(refused)?;
    guesses.titles.truncate(MOST);
    let held = held(&pool, session.user, &guesses.titles).await?;
    Ok(Json(Titles {
        titles: sorted(guesses.titles, &held, &session.rights.age),
    }))
}

async fn held(pool: &PgPool, account: Uuid, guesses: &[Guess]) -> sqlx::Result<Vec<Held>> {
    let part = |of: fn(&Guess) -> &str| -> Vec<String> {
        // PostgreSQL stores no zero byte.
        guesses
            .iter()
            .map(|one| of(one).replace('\0', ""))
            .collect()
    };
    // The same title, a year apart at most, because release years differ
    // between countries. Then a longer title of the same year among all names
    // that the search knows, which holds those of other countries.
    sqlx::query_as(
        "SELECT g.n,m.id,m.display_title AS title,m.year,m.min_age,
             EXISTS (SELECT FROM library_access a WHERE a.library_id=m.library_id AND a.account_id=$5)
             AND coalesce(m.min_age,(SELECT age_unrated($5)))<=(SELECT age_ceiling($5)) AS open
         FROM (SELECT n,CASE WHEN film THEN 'movie' ELSE 'series' END AS kind,year,t.name
             FROM unnest($1::text[],$2::text[],$3::int[],$4::bool[])
                 WITH ORDINALITY o(title,original,year,film,n)
             CROSS JOIN LATERAL (SELECT DISTINCT heya_search_title(x) AS name
                 FROM unnest(ARRAY[title,original]) x) t
             WHERE t.name<>'') g
         CROSS JOIN LATERAL (
             SELECT e.id,e.library_id,e.display_title,e.year,e.min_age,true AS exact
             FROM entities e WHERE e.available AND e.kind=g.kind
               AND heya_search_squashed(e.search_title)=heya_search_squashed(g.name)
               AND e.year BETWEEN g.year-1 AND g.year+1
             UNION ALL
             SELECT e.id,e.library_id,e.display_title,e.year,e.min_age,false
             FROM entities e WHERE e.available AND e.kind=g.kind AND e.year=g.year
               AND length(g.name)>=8
               AND strpos(' '||e.search_loose||' ',' '||heya_search_loose(g.name)||' ')>0) m
         ORDER BY g.n,m.exact DESC,abs(m.year-g.year),m.id",
    )
    .bind(part(|one| &one.title))
    .bind(part(|one| &one.original_title))
    // No year of a film is outside of these, and the sums above stay small.
    .bind(guesses.iter().map(|one| one.year.clamp(1, 9_999)).collect::<Vec<_>>())
    .bind(guesses.iter().map(|one| one.film).collect::<Vec<_>>())
    .bind(account)
    .fetch_all(pool)
    .await
}

/// What the account can open first, then what is not there. A title that the
/// age limit closes is left out, also when only another library has it.
fn sorted(guesses: Vec<Guess>, held: &[Held], age: &Age) -> Vec<Title> {
    let (mut own, mut others) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for (guess, n) in guesses.into_iter().zip(1..) {
        let kind = if guess.film { "film" } else { "show" };
        let of = || held.iter().filter(|held| held.n == n);
        if let Some(open) = of().find(|held| held.open) {
            if seen.insert(open.id) {
                own.push(Title {
                    kind,
                    id: Some(open.id),
                    title: open.title.clone(),
                    year: open.year,
                    why: guess.why,
                });
            }
            continue;
        }
        let closed = age
            .max_age
            .is_some_and(|max| of().any(|held| held.min_age.is_some_and(|age| age > max)));
        if closed || age.hides_unheld() || guess.title.trim().is_empty() {
            continue;
        }
        others.push(Title {
            kind,
            id: None,
            title: guess.title,
            year: Some(guess.year),
            why: guess.why,
        });
    }
    own.append(&mut others);
    own
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_titles_come_first_and_closed_ones_not_at_all() {
        let guesses = || {
            ["Far", "Own", "Grown", "Own again"]
                .map(|title| Guess {
                    film: true,
                    title: title.into(),
                    original_title: title.into(),
                    year: 2000,
                    why: String::new(),
                })
                .into()
        };
        let id = Uuid::new_v4();
        let item = |n, id, min_age, open| Held {
            n,
            id,
            title: "Own".into(),
            year: Some(2001),
            min_age,
            open,
        };
        let held = [
            item(2, id, Some(7), true),
            item(3, Uuid::new_v4(), Some(17), false),
            item(4, id, Some(7), true),
        ];
        let names = |age: Age| -> Vec<(String, bool)> {
            sorted(guesses(), &held, &age)
                .into_iter()
                .map(|title| (title.title, title.id.is_some()))
                .collect()
        };
        let one = |title: &str, own| (title.to_owned(), own);
        // Without a limit, one in a closed library is just not there.
        assert_eq!(
            names(Age::default()),
            [one("Own", true), one("Far", false), one("Grown", false)]
        );
        let limit = |show_unrated| Age {
            max_age: Some(12),
            show_unrated,
        };
        assert_eq!(names(limit(true)), [one("Own", true), one("Far", false)]);
        assert_eq!(names(limit(false)), [one("Own", true)]);
    }
}
