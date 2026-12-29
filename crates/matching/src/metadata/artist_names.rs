//! Whether MusicBrainz has an artist of exactly a joined name from file tags.
//!
//! The credit rule keeps such a name whole until this is answered. A name that
//! is no artist is then cut in the songs that hold it.

use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{
    Client, Read,
    api::{Detail, Search},
};
use sqlx::PgPool;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

/// The service takes the searches of one batch in one request.
const BATCH: i64 = 100;
const PAUSE: Duration = Duration::from_secs(60);
const PATIENCE: Duration = Duration::from_secs(60);
const HITS: i64 = 10;

pub async fn run(pool: &PgPool, client: &Client) {
    loop {
        match pass(pool, client).await {
            // More may be due.
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(target: "heya::metadata::artist_names", %error, "could not ask about joined artist names")
            }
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
        // MusicBrainz sets typographic hyphens and apostrophes; tags rarely do.
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' => '\'',
            c => c,
        })
        .collect();
    lower
        .split_whitespace()
        .map(|word| match word {
            "and" | "+" | "x" | "×" | "vs" | "vs." | "versus" => "&",
            word => word,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// An artist that the search for a name returned.
struct Found {
    id: Uuid,
    title: String,
    aliases: Vec<String>,
    group: bool,
}

/// The artist that bears `name` as one. An alias counts like the name where it
/// can only mean a duo or band: one artist has it, and that artist is a group or
/// joins names itself. A single person's alias says nothing about "A & B".
fn bearer(name: &str, found: &[Found]) -> Option<(Uuid, String)> {
    let name = plain(name);
    let aliased: Vec<&Found> = found
        .iter()
        .filter(|artist| artist.aliases.iter().any(|alias| plain(alias) == name))
        .collect();
    let artist = match aliased.as_slice() {
        [artist] if artist.group || plain(&artist.title).contains(" & ") => Some(*artist),
        _ => None,
    };
    artist.map(|artist| (artist.id, artist.title.clone()))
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
    let titled = hits
        .iter()
        .filter(|hit| plain(&hit.title) == plain(name))
        .find_map(|hit| Some((hit.musicbrainz?, hit.title.clone())));
    if titled.is_some() {
        return Some(titled);
    }
    // A search answer carries no aliases; the records do.
    let mut found = Vec::new();
    for hit in hits {
        let (Some(id), Some(mbid)) = (hit.id, hit.musicbrainz) else {
            continue;
        };
        let read = tokio::time::timeout(PATIENCE, client.record(id, None, None))
            .await
            .ok()?
            .ok()?;
        let Read::Found { value, .. } = read else {
            return None;
        };
        let group = matches!(&value.record.detail,
            Detail::Artist(artist) if artist.category.as_deref() == Some("Group"));
        found.push(Found {
            id: mbid,
            title: value.record.title,
            aliases: value.record.aliases,
            group,
        });
    }
    Some(bearer(name, &found))
}

/// Ask for the next names, and say whether more may be due.
async fn pass(pool: &PgPool, client: &Client) -> Result<bool> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM music_artist_names
         WHERE mbid IS NULL AND (checked_at IS NULL OR checked_at<now()-interval '90 days')
             AND (tried_at IS NULL OR tried_at<now()-interval '1 hour')
         ORDER BY tried_at NULLS FIRST,checked_at NULLS FIRST LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let asked = join_all(
        names
            .iter()
            .map(async |name| (name, find(client, name).await)),
    )
    .await;
    let mut answers = Vec::new();
    let mut failed = Vec::new();
    for (name, answer) in asked {
        match answer {
            Some(found) => answers.push((name, found)),
            None => failed.push(name.as_str()),
        }
    }
    // Names that get no answer go to the back, so that they starve no other.
    sqlx::query("UPDATE music_artist_names SET tried_at=now() WHERE name=ANY($1)")
        .bind(&failed)
        .execute(pool)
        .await?;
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
    crate::library::tidy_credits(&mut tx, &songs, true).await?;
    tx.commit().await?;
    Ok(names.len() == BATCH as usize)
}

#[cfg(test)]
mod tests {
    use super::{Found, bearer, plain};
    use uuid::Uuid;

    #[test]
    fn an_alias_counts_where_it_means_one_duo_or_band() {
        let artist = |id, title: &str, group| Found {
            id: Uuid::from_u128(id),
            title: title.into(),
            aliases: vec!["Sultan & Ned Shepard".into()],
            group,
        };
        let id = |found: &[Found]| bearer("sultan & ned shepard", found).map(|(id, _)| id);
        let one = Some(Uuid::from_u128(1));
        assert_eq!(id(&[artist(1, "Sultan + Shepard", true)]), one);
        assert_eq!(id(&[artist(1, "Sultan + Shepard", false)]), one);
        assert_eq!(id(&[artist(1, "Shepard", true)]), one);
        assert_eq!(id(&[artist(1, "Ned Shepard", false)]), None);
        assert_eq!(
            id(&[artist(1, "A & B", true), artist(2, "C & D", true)]),
            None
        );
    }

    #[test]
    fn spellings_of_one_joined_name_compare_equal() {
        assert_eq!(plain("Gioli and Assia"), plain("Giolì & Assia"));
        assert_eq!(
            plain("DJ Antoine VS. Mad Mark"),
            plain("DJ Antoine vs Mad Mark")
        );
        assert_eq!(plain("Rocco vs. Bass-T"), plain("Rocco & Bass\u{2010}T"));
        assert_eq!(plain("Guns N' Roses"), plain("Guns N\u{2019} Roses"));
        assert_ne!(
            plain("Piet Blank, Jaspa Jones"),
            plain("Piet Blank & Jaspa Jones")
        );
    }
}
