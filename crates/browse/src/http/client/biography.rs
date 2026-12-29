//! The biography of an artist in the reader's language. The page of the artist
//! has the text in the library's language, and this one is asked for beside it.
use std::sync::LazyLock;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use heya_metadata_client::{Client, Error, Read};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Identity, Session,
    display::extras::{Credit, text_credit},
    music_lookup::{Lazy, known},
};
use crate::http::{ApiError, people::tag};

static TEXTS: LazyLock<Lazy<Biography, (Uuid, String)>> = LazyLock::new(Lazy::new);

#[derive(Deserialize, JsonSchema)]
pub struct BiographyQuery {
    /// The reader's language, such as `da`, `pt-BR` or `zh-Hans`.
    language: String,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
#[schemars(rename = "ArtistBiography")]
pub struct Biography {
    /// `ready`, or `pending` when the same request should be sent again.
    state: String,
    /// Null when the text of the artist's page stays: somebody wrote it or it
    /// is in their files, or there is none in this language.
    text: Option<String>,
    /// The language of the text.
    language: Option<String>,
    /// Name it with its link beside the text.
    source: Option<Credit>,
}

pub async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<BiographyQuery>,
) -> Result<Json<Biography>, ApiError> {
    let wanted = named(&query.language).ok_or_else(super::invalid)?;
    let (artist, lookups) = known(&pool, session.user, id).await?;
    let own: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND key IN ('overview','summary'))
             OR EXISTS(SELECT FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='overview')",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    let found = match artist {
        Some(artist) if !own => {
            let language = wanted.clone();
            let ask = move |client| ask(client, artist, language);
            let settled = |found: &Biography| found.state != "pending";
            TEXTS
                .get_when((artist, wanted), lookups, settled, ask)
                .await?
        }
        _ => Some(Default::default()),
    };
    let mut found = found.map_or_else(pending, |found| (*found).clone());
    if found.state.is_empty() {
        found.state = "ready".into();
    }
    Ok(Json(found))
}

/// A language as Heya Metadata names it. It knows Chinese by its regions.
fn named(language: &str) -> Option<String> {
    match language {
        "zh-Hans" => Some("zh-CN".into()),
        "zh-Hant" => Some("zh-TW".into()),
        "nb" => Some("no".into()),
        "nb-NO" => Some("no-NO".into()),
        language => tag(language).then(|| language.to_owned()),
    }
}

fn pending() -> Biography {
    Biography {
        state: "pending".into(),
        ..Default::default()
    }
}

async fn ask(client: Client, mut artist: Uuid, language: String) -> Result<Biography, Error> {
    // An artist that was merged into another one leads there.
    for _ in 0..3 {
        match client.record(artist, Some(&language), None).await? {
            Read::Found { value, .. } => return Ok(shown(&json!(value.record), &language)),
            Read::Redirect(current) if current != artist => artist = current,
            Read::Pending(_) => return Ok(pending()),
            Read::Redirect(_) | Read::Unchanged { .. } => break,
        }
    }
    Ok(Default::default())
}

/// The text of the record, if it is in the language that was asked for.
fn shown(record: &Value, wanted: &str) -> Biography {
    let word = |language: &str| {
        let word = language.split('-').next().unwrap_or_default();
        if word == "nb" { "no" } else { word }.to_lowercase()
    };
    let language = record["evidence"]["overview"]["language"].as_str();
    let text = record["overview"].as_str().map(str::trim);
    match (text, language) {
        (Some(text), Some(language)) if !text.is_empty() && word(language) == word(wanted) => {
            Biography {
                state: "ready".into(),
                text: Some(text.into()),
                language: Some(language.into()),
                source: text_credit(record),
            }
        }
        _ => Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_text_in_the_wanted_language_with_its_source() {
        let record = json!({
            "overview": "Papirhavn er et band.",
            "ids": {"wikipedia": "da:Papirhavn (band)"},
            "evidence": {"overview": {"source": "wikipedia", "language": "da"}},
        });
        let found = json!(shown(&record, "da-DK"));
        assert_eq!(found["text"], "Papirhavn er et band.");
        assert_eq!(
            found["source"],
            json!({"name": "Wikipedia", "url": "https://da.wikipedia.org/wiki/Papirhavn_(band)",
                "license": "CC BY-SA 4.0",
                "license_url": "https://creativecommons.org/licenses/by-sa/4.0/"})
        );
        assert_eq!(json!(shown(&record, "de-DE"))["text"], Value::Null);
        assert_eq!(named("zh-Hans").as_deref(), Some("zh-CN"));
        assert_eq!(named("pt-BR").as_deref(), Some("pt-BR"));
        assert_eq!(named("../da"), None);
    }
}
