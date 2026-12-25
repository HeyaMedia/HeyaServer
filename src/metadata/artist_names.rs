//! Whether MusicBrainz has an artist of exactly a joined name from file tags.
//!
//! The credit rule keeps such a name whole until this is answered. A name that
//! is no artist is then cut in the songs that hold it.

use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{Client, api::Search};
use sqlx::PgPool;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

/// The service takes the searches of one batch in one request.
const BATCH: i64 = 100;
const PAUSE: Duration = Duration::from_secs(60);
const PATIENCE: Duration = Duration::from_secs(60);
const HITS: i64 = 10;

pub(crate) async fn run(pool: &PgPool, client: &Client) {
    loop {
        match pass(pool, client).await {
            // More may be due.
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not ask about joined artist names"),
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// A name as two spellings of it compare: without case and accents, and with
/// one sign for those that join names.
fn plain(name: &str) -> String {
    let lower: String = name
        .nfd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(char::to_lowercase)
        .collect();
    lower
        .split_whitespace()
        .map(|word| match word {
            "and" | "+" | "x" | "×" | "vs" | "vs." | "versus" => "&",
            "’" => "'",
            word => word,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Nothing when the service gave no answer.
async fn find(client: &Client, name: &str) -> Option<Option<(Uuid, String)>> {
    let query = Search {
        q: name.to_owned(),
        kind: Some("artist".into()),
        limit: Some(HITS),
        saved: Some(true),
        ..Default::default()
    };
    let hits = tokio::time::timeout(PATIENCE, client.search(&query))
        .await
        .ok()?
        .ok()?;
    Some(
        hits.into_iter()
            .filter(|hit| plain(&hit.title) == plain(name))
            .find_map(|hit| Some((hit.musicbrainz?, hit.title))),
    )
}

/// Ask for the next names, and say whether a full batch was answered.
async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM music_artist_names
         WHERE mbid IS NULL AND (checked_at IS NULL OR checked_at<now()-interval '90 days')
         ORDER BY checked_at NULLS FIRST LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let answers = join_all(names.iter().map(async |name| {
        let found = find(client, name).await?;
        Some((name, found))
    }))
    .await;
    let answers: Vec<_> = answers.into_iter().flatten().collect();
    if answers.is_empty() {
        return Ok(false);
    }
    let mut tx = pool.begin().await?;
    for (name, found) in &answers {
        sqlx::query(
            "UPDATE music_artist_names SET mbid=$2,title=$3,checked_at=now() WHERE name=$1",
        )
        .bind(name)
        .bind(found.as_ref().map(|(id, _)| *id))
        .bind(found.as_ref().map(|(_, title)| title))
        .execute(&mut *tx)
        .await?;
    }
    // Cut what waited for these answers.
    let patterns: Vec<String> = answers
        .iter()
        .map(|(name, _)| {
            let escaped = name
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{escaped}%")
        })
        .collect();
    let songs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT entity_id FROM music_contributors
         WHERE source='local' AND lower(name) LIKE ANY($1)",
    )
    .bind(&patterns)
    .fetch_all(&mut *tx)
    .await?;
    crate::library::tidy_credits(&mut tx, &songs, &mut None).await?;
    tx.commit().await?;
    Ok(names.len() == BATCH as usize && answers.len() == names.len())
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn spellings_of_one_joined_name_compare_equal() {
        assert_eq!(plain("Gioli and Assia"), plain("Giolì & Assia"));
        assert_eq!(
            plain("DJ Antoine VS. Mad Mark"),
            plain("DJ Antoine vs Mad Mark")
        );
        assert_ne!(
            plain("Piet Blank, Jaspa Jones"),
            plain("Piet Blank & Jaspa Jones")
        );
    }
}
