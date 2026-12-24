//! What is around the titles: their genres and studios, and titles like one.

use axum::{Json, extract::State};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    answer::{Answer, Refusal, id, time},
    item::{self, Item, Parts, json},
    lists::{self, Names, Parent, exists, named, page, parts, window},
    params::Params,
    session::Caller,
};
use crate::rights::age_open;

/// The kinds of films and shows that an app names, or both.
fn kinds(params: &Params, name: &str) -> Vec<String> {
    let mut wanted = params.list(name).peekable();
    if wanted.peek().is_none() {
        return vec!["movie".into(), "series".into()];
    }
    wanted
        .map(str::to_ascii_lowercase)
        .filter(|kind| kind == "movie" || kind == "series")
        .collect()
}

/// The library that an app names, or all of them.
async fn within(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Vec<Uuid>> {
    match params.id("parentid")? {
        None => Ok(caller.rights.libraries.clone()),
        Some(id) => match lists::parent(pool, caller, id).await? {
            Parent::Library(id) => Ok(vec![id]),
            _ => Ok(Vec::new()),
        },
    }
}

/// The values that films and shows have for one of these keys, by name. A show
/// has its network where a film has its studio.
async fn values(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    keys: &[&str],
) -> Answer<Vec<String>> {
    let libraries = within(pool, caller, params).await?;
    Ok(sqlx::query_scalar(concat!(
        "SELECT min(d.value) FROM entities e JOIN entities_details d ON d.entity_id=e.id
         WHERE e.library_id=ANY($1) AND e.kind=ANY($2) AND e.available AND d.key=ANY($3)
           AND ($4::text IS NULL OR strpos(lower(d.value),lower($4))>0)",
        age_open!("e", "$5"),
        " GROUP BY lower(d.value) ORDER BY lower(d.value)"
    ))
    .bind(libraries)
    .bind(kinds(params, "includeitemtypes"))
    .bind(keys)
    .bind(params.get("searchterm"))
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?)
}

/// One page of names that an app can filter by.
fn shelf(
    kind: &'static str,
    space: &str,
    names: Vec<String>,
    params: &Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(params)?;
    let total = names.len() as i64;
    let items = names
        .into_iter()
        .skip(start as usize)
        .take(limit as usize)
        .map(|name| {
            let own = item::named(space, name);
            item::plain(kind, own.id, own.name)
        })
        .collect::<Answer<Vec<Item>>>()?;
    json(&item::Page {
        items,
        total_record_count: total,
        start_index: start,
    })
}

pub(super) async fn genres(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let found = values(&pool, &caller, &params, &["genre"]).await?;
    shelf("Genre", "genre", found, &params)
}

pub(super) async fn studios(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let found = values(&pool, &caller, &params, &["studio", "network"]).await?;
    shelf("Studio", "studio", found, &params)
}

async fn years(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Vec<i32>> {
    let libraries = within(pool, caller, params).await?;
    Ok(sqlx::query_scalar(concat!(
        "SELECT DISTINCT e.year FROM entities e WHERE e.library_id=ANY($1) AND e.kind=ANY($2)
           AND e.available AND e.year IS NOT NULL",
        age_open!("e", "$3"),
        " ORDER BY e.year"
    ))
    .bind(libraries)
    .bind(kinds(params, "includeitemtypes"))
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?)
}

/// What a list can be narrowed to. Heya keeps no tags of its own.
pub(super) async fn filters(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (genres, ratings, years) = tokio::try_join!(
        values(&pool, &caller, &params, &["genre"]),
        values(&pool, &caller, &params, &["content_rating"]),
        years(&pool, &caller, &params)
    )?;
    Ok(Json(json!({
        "Genres": genres, "Tags": [], "OfficialRatings": ratings, "Years": years,
    })))
}

pub(super) async fn filters2(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let genres = values(&pool, &caller, &params, &["genre"]).await?;
    let genres: Vec<_> = genres
        .into_iter()
        .map(|name| item::named("genre", name))
        .collect();
    json(&json!({
        "Genres": genres, "Tags": [], "AudioLanguages": [], "SubtitleLanguages": [],
    }))
}

/// Films and shows that share the most genres and keywords with this one.
pub(super) async fn similar(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    exists(&pool, &caller, own).await?;
    let (_, limit) = window(&params)?;
    let found: Vec<Uuid> = sqlx::query_scalar(concat!(
        "WITH own AS MATERIALIZED (SELECT e.kind,e.year,
                 ARRAY(SELECT value FROM entities_details WHERE entity_id=$1 AND key='genre') AS genres,
                 ARRAY(SELECT value FROM entities_details WHERE entity_id=$1 AND key='keyword') AS words
             FROM entities e WHERE e.id=$1 AND e.kind IN ('movie','series'))
         SELECT e.id FROM own CROSS JOIN entities e CROSS JOIN LATERAL (
             SELECT count(*) FILTER (WHERE d.key='genre' AND d.value=ANY(own.genres)) AS genres,
                 count(*) FILTER (WHERE d.key='keyword' AND d.value=ANY(own.words)) AS words
             FROM entities_details d WHERE d.entity_id=e.id AND d.key IN ('genre','keyword')) near
         WHERE e.kind=own.kind AND e.library_id=ANY($2) AND e.available AND e.id<>$1
           AND near.genres>0",
        age_open!("e", "$3"),
        " ORDER BY near.genres+2*near.words DESC,abs(e.year-own.year) NULLS LAST,
             e.audience_rating DESC NULLS LAST,e.id LIMIT $4"
    ))
    .bind(own)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .bind(limit.min(100))
    .fetch_all(&pool)
    .await?;
    json(&page(
        item::read(&pool, &caller, &found, parts(&params)).await?,
        0,
    ))
}

/// Films and shows that the account has not watched, in any order.
pub(super) async fn suggestions(
    caller: Caller,
    pool: State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let kinds = kinds(&params, "type").join(",");
    if kinds.is_empty() {
        return json(&page(Vec::<Item>::new(), 0));
    }
    let fixed = format!("recursive=true&isPlayed=false&sortBy=Random&includeItemTypes={kinds}");
    lists::items(caller, pool, Params::read(&fixed).or(params)).await
}

/// Episodes that aired since yesterday or will air, the first one first. Only
/// those that are there, because an app offers to play what it lists.
pub(super) async fn upcoming(
    caller: Caller,
    State(pool): State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(&params)?;
    let libraries = within(&pool, &caller, &params).await?;
    let found: Vec<(Uuid, i64)> = sqlx::query_as(concat!(
        "SELECT e.id,count(*) OVER () FROM entities e
         WHERE e.library_id=ANY($1) AND e.kind='episode' AND e.available
           AND e.release_date>=current_date-1",
        age_open!("e", "$2"),
        " ORDER BY e.release_date,e.sort_title,e.id OFFSET $3 LIMIT $4"
    ))
    .bind(libraries)
    .bind(caller.rights.account)
    .bind(start)
    .bind(limit)
    .fetch_all(&pool)
    .await?;
    let total = found.first().map_or(start, |(_, total)| *total);
    let ids: Vec<Uuid> = found.into_iter().map(|(id, _)| id).collect();
    json(&item::Page {
        items: item::read(&pool, &caller, &ids, parts(&params)).await?,
        total_record_count: total,
        start_index: start,
    })
}

/// The season, the show and the library that a title is in, the nearest first.
pub(super) async fn ancestors(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    exists(&pool, &caller, own).await?;
    let (library, parent, above): (Uuid, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT e.library_id,e.parent_id,p.parent_id FROM entities e
         LEFT JOIN entities p ON p.id=e.parent_id WHERE e.id=$1",
    )
    .bind(own)
    .fetch_one(&pool)
    .await?;
    let above: Vec<Uuid> = [parent, above].into_iter().flatten().collect();
    let mut items = item::read(&pool, &caller, &above, Parts::Card).await?;
    items.push(lists::view(&pool, &caller, library).await?);
    json(&items)
}

/// Heya does not offer these for a title yet, so it has none.
pub(super) async fn no_list(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    exists(&pool, &caller, named(&names, "item")?).await?;
    json(&page(Vec::<Item>::new(), 0))
}

fn no_theme(own: Uuid) -> Value {
    json!({"OwnerId": id(own), "Items": [], "TotalRecordCount": 0, "StartIndex": 0})
}

pub(super) async fn theme(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    exists(&pool, &caller, own).await?;
    Ok(Json(no_theme(own)))
}

pub(super) async fn themes(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    exists(&pool, &caller, own).await?;
    let none = no_theme(own);
    Ok(Json(json!({
        "ThemeVideosResult": none, "ThemeSongsResult": none, "SoundtrackSongsResult": none,
    })))
}

/// Pictures that the server does not have. Apps then draw their own.
pub(super) async fn no_picture() -> Refusal {
    Refusal::Missing
}

pub(super) async fn clock() -> Json<Value> {
    let now = time(chrono::Utc::now());
    Json(json!({"RequestReceptionTime": now, "ResponseTransmissionTime": now}))
}

/// Languages that an app offers for sound and subtitles: name, two letters, and
/// the codes of three letters.
const LANGUAGES: [(&str, &str, &[&str]); 44] = [
    ("Arabic", "ar", &["ara"]),
    ("Basque", "eu", &["baq", "eus"]),
    ("Bengali", "bn", &["ben"]),
    ("Bulgarian", "bg", &["bul"]),
    ("Catalan", "ca", &["cat"]),
    ("Chinese", "zh", &["chi", "zho"]),
    ("Croatian", "hr", &["hrv"]),
    ("Czech", "cs", &["cze", "ces"]),
    ("Danish", "da", &["dan"]),
    ("Dutch", "nl", &["dut", "nld"]),
    ("English", "en", &["eng"]),
    ("Estonian", "et", &["est"]),
    ("Finnish", "fi", &["fin"]),
    ("French", "fr", &["fre", "fra"]),
    ("German", "de", &["ger", "deu"]),
    ("Greek", "el", &["gre", "ell"]),
    ("Hebrew", "he", &["heb"]),
    ("Hindi", "hi", &["hin"]),
    ("Hungarian", "hu", &["hun"]),
    ("Icelandic", "is", &["ice", "isl"]),
    ("Indonesian", "id", &["ind"]),
    ("Irish", "ga", &["gle"]),
    ("Italian", "it", &["ita"]),
    ("Japanese", "ja", &["jpn"]),
    ("Korean", "ko", &["kor"]),
    ("Latvian", "lv", &["lav"]),
    ("Lithuanian", "lt", &["lit"]),
    ("Malay", "ms", &["may", "msa"]),
    ("Norwegian", "no", &["nor"]),
    ("Persian", "fa", &["per", "fas"]),
    ("Polish", "pl", &["pol"]),
    ("Portuguese", "pt", &["por"]),
    ("Romanian", "ro", &["rum", "ron"]),
    ("Russian", "ru", &["rus"]),
    ("Serbian", "sr", &["srp"]),
    ("Slovak", "sk", &["slo", "slk"]),
    ("Slovenian", "sl", &["slv"]),
    ("Spanish", "es", &["spa"]),
    ("Swedish", "sv", &["swe"]),
    ("Tamil", "ta", &["tam"]),
    ("Thai", "th", &["tha"]),
    ("Turkish", "tr", &["tur"]),
    ("Ukrainian", "uk", &["ukr"]),
    ("Vietnamese", "vi", &["vie"]),
];

pub(super) async fn languages(_: Caller) -> Json<Value> {
    Json(
        LANGUAGES
            .iter()
            .map(|(name, two, three)| {
                json!({
                    "Name": name, "DisplayName": name, "TwoLetterISOLanguageName": two,
                    "ThreeLetterISOLanguageName": three[0], "ThreeLetterISOLanguageNames": three,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_films_and_shows_have_these_lists() {
        let read = |query| kinds(&Params::read(query), "includeitemtypes");
        assert_eq!(read(""), ["movie", "series"]);
        assert_eq!(read("includeItemTypes=Movie,Audio"), ["movie"]);
        assert!(read("includeItemTypes=MusicAlbum").is_empty());
    }
}
