//! What an app keeps on the server for an account, such as the order of a
//! library. Heya gives it back and uses none of it.

use std::collections::BTreeMap;

use axum::{Json, body::Bytes, extract::State, http::StatusCode};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    answer::{Answer, Refusal},
    lists::Names,
    params::Params,
    session::Caller,
};

/// The most values that an app can keep for one page, and all apps together
/// for one account.
const PAGE: usize = 200;
const ALL: i64 = 2_000;

/// Names that the app chose itself are kept with this in front.
const OWN: &str = "own:";

/// The app and the page that a request names.
fn place(names: &Names, params: &Params) -> Answer<(String, String)> {
    let page = names.get("name").cloned().unwrap_or_default();
    let app = params.get("client").unwrap_or("emby").to_owned();
    if page.chars().count() > 100 || app.chars().count() > 100 {
        return Err(Refusal::Invalid("displayPreferencesId"));
    }
    Ok((app, page))
}

/// The usual values, as a real server gives them to an app that kept none.
fn usual(app: &str, page: &str) -> Map<String, Value> {
    let Value::Object(fields) = json!({
        "Id": page,
        "SortBy": "SortName",
        "RememberIndexing": false,
        "PrimaryImageHeight": 250,
        "PrimaryImageWidth": 250,
        "CustomPrefs": {},
        "ScrollDirection": "Horizontal",
        "ShowBackdrop": true,
        "RememberSorting": false,
        "SortOrder": "Ascending",
        "ShowSidebar": false,
        "Client": app,
    }) else {
        return Map::new();
    };
    fields
}

/// The kept values in the form that the apps read.
fn shown(app: &str, page: &str, kept: Vec<(String, String)>) -> Value {
    let mut fields = usual(app, page);
    let mut own = Map::new();
    for (key, value) in kept {
        if let Some(name) = key.strip_prefix(OWN) {
            own.insert(name.to_owned(), Value::String(value));
        } else if let Ok(value) = serde_json::from_str(&value) {
            fields.insert(key, value);
        }
    }
    fields.insert("CustomPrefs".into(), Value::Object(own));
    Value::Object(fields)
}

/// The values to keep. Apps send numbers and switches of their own as text.
fn sent(body: &[u8]) -> Answer<BTreeMap<String, String>> {
    let Ok(Value::Object(fields)) = serde_json::from_slice(body) else {
        return Err(Refusal::Invalid("displayPreferences"));
    };
    let mut kept = BTreeMap::new();
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("CustomPrefs", Value::Object(own)) => {
                for (name, value) in own {
                    let value = match value {
                        Value::Null => continue,
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    kept.insert(format!("{OWN}{name}"), value);
                }
            }
            // Only values of the kind that the usual ones have come back.
            (
                "SortBy" | "SortOrder" | "ScrollDirection" | "ViewType" | "IndexBy",
                value @ Value::String(_),
            )
            | (
                "RememberIndexing" | "RememberSorting" | "ShowBackdrop" | "ShowSidebar",
                value @ Value::Bool(_),
            ) => {
                let known = match key.as_str() {
                    "SortOrder" => ["Ascending", "Descending"]
                        .map(Value::from)
                        .contains(&value),
                    "ScrollDirection" => {
                        ["Horizontal", "Vertical"].map(Value::from).contains(&value)
                    }
                    _ => true,
                };
                if known {
                    kept.insert(key, value.to_string());
                }
            }
            ("PrimaryImageHeight" | "PrimaryImageWidth", Value::Number(size)) => {
                if size
                    .as_i64()
                    .is_some_and(|size| (0..10_000).contains(&size))
                {
                    kept.insert(key, size.to_string());
                }
            }
            _ => {}
        }
    }
    let fits = kept.len() <= PAGE
        && kept
            .iter()
            .all(|(key, value)| key.chars().count() <= 200 && value.chars().count() <= 4_000)
        // Text of the database cannot hold this one.
        && !kept.iter().any(|(key, value)| key.contains('\0') || value.contains('\0'));
    fits.then_some(kept)
        .ok_or(Refusal::Invalid("displayPreferences"))
}

pub(super) async fn read(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let (app, page) = place(&names, &params)?;
    let kept = sqlx::query_as(
        "SELECT key,value FROM app_settings WHERE account_id=$1 AND app=$2 AND page=$3",
    )
    .bind(caller.rights.account)
    .bind(&app)
    .bind(&page)
    .fetch_all(&pool)
    .await?;
    Ok(Json(shown(&app, &page, kept)))
}

/// The page as the app has it now takes the place of the one that was kept.
pub(super) async fn keep(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
    body: Bytes,
) -> Answer<StatusCode> {
    let (app, page) = place(&names, &params)?;
    let (keys, values): (Vec<String>, Vec<String>) = sent(&body)?.into_iter().unzip();
    let account = caller.rights.account;
    let mut tx = pool.begin().await?;
    // One at a time for an account, so that the limit holds.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('app_settings:'||$1::text,0))")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM app_settings WHERE account_id=$1 AND app=$2 AND page=$3")
        .bind(account)
        .bind(&app)
        .bind(&page)
        .execute(&mut *tx)
        .await?;
    let others: i64 = sqlx::query_scalar("SELECT count(*) FROM app_settings WHERE account_id=$1")
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
    if others + keys.len() as i64 > ALL {
        return Err(Refusal::Invalid("displayPreferences"));
    }
    sqlx::query(
        "INSERT INTO app_settings(account_id,app,page,key,value)
         SELECT $1,$2,$3,k,v FROM unnest($4::text[],$5::text[]) x(k,v)",
    )
    .bind(account)
    .bind(&app)
    .bind(&page)
    .bind(&keys)
    .bind(&values)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_page_comes_back() {
        let body = json!({"Id": "x", "SortBy": "DateCreated", "SortOrder": "Descending",
            "PrimaryImageWidth": 300, "RememberSorting": true, "ScrollDirection": "Sideways",
            "CustomPrefs": {"PosterSize": "MED", "none": null, "rows": 3}, "Unknown": 1});
        let kept = sent(body.to_string().as_bytes()).unwrap();
        let page = shown("tv", "films", kept.into_iter().collect());
        assert_eq!(page["SortBy"], "DateCreated");
        assert_eq!(page["SortOrder"], "Descending");
        assert_eq!(page["PrimaryImageWidth"], 300);
        assert_eq!(page["RememberSorting"], true);
        // An app would refuse a page with a word that it does not know.
        assert_eq!(page["ScrollDirection"], "Horizontal");
        assert_eq!(
            page["CustomPrefs"],
            json!({"PosterSize": "MED", "rows": "3"})
        );
        assert_eq!(
            (&page["Id"], &page["Client"]),
            (&"films".into(), &"tv".into())
        );
        assert!(page.get("Unknown").is_none());
    }

    #[test]
    fn a_page_has_a_size() {
        let many: Map<String, Value> = (0..=PAGE).map(|n| (n.to_string(), "".into())).collect();
        assert!(sent(json!({"CustomPrefs": many}).to_string().as_bytes()).is_err());
        let long = json!({"CustomPrefs": {"a": "x".repeat(4_001)}});
        assert!(sent(long.to_string().as_bytes()).is_err());
        assert!(sent(b"[]").is_err());
        assert!(sent(b"{\"CustomPrefs\":{\"a\":\"\\u0000\"}}").is_err());
    }
}
