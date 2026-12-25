//! One artist name written with other apostrophes, hyphens, spaces or
//! punctuation is one artist.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use sqlx::PgConnection;
use uuid::Uuid;

use super::plan::artist_key;
use crate::{library::parse::Entry, metadata::name_key};

/// By a lowercased name: the key and the name of the artist it stands for.
pub(super) type Spellings = HashMap<String, (String, String)>;

/// The artists whose name is equal after the fold. An index holds the folded
/// name, so this expression and that of the migration are one.
const SAME_KEY: &str = "SELECT e.entity_key,e.title,m.provider_entity_key::text,
             (SELECT lower(d.value) FROM entities_details d
                 WHERE d.entity_id=e.id AND d.key='musicbrainz' AND d.ordinal=0),
             (SELECT count(*) FROM entities a JOIN entities t ON t.parent_id=a.id
                 WHERE a.parent_id=e.id AND t.available)
         FROM entities e LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.library_id=$1 AND e.kind='artist' AND e.available
           AND octet_length(e.title)<=2000
           AND regexp_replace(lower(normalize(e.title,NFKC)),'[^[:alnum:]]','','g')=ANY($2)";

struct Existing {
    key: String,
    title: String,
    record: Option<String>,
    mbid: Option<String>,
    songs: i64,
}

/// A name that has its own artist keeps it. Another takes the artist of the
/// library that is equal after the fold, or one spelling of the incoming
/// names, so that no second artist is made.
pub(super) async fn load(
    conn: &mut PgConnection,
    library_id: Uuid,
    entries: &[(Uuid, Option<&Entry>)],
) -> Result<Spellings> {
    let mut found = Spellings::new();
    // By lowercased name: the name as written, and the IDs that its tags give.
    let mut names = BTreeMap::<String, (String, BTreeSet<String>)>::new();
    for (_, entry) in entries {
        let Some(entry) = entry else { continue };
        for (name, own) in [(&entry.creator, true), (&entry.artist, false)] {
            let Some(name) = name.as_deref().map(str::trim).filter(|n| !n.is_empty()) else {
                continue;
            };
            let held = names
                .entry(name.to_lowercase())
                .or_insert_with(|| (name.to_owned(), BTreeSet::new()));
            if own {
                held.1.extend(entry.ids.get("musicbrainz_artist").cloned());
            }
        }
    }
    if names.is_empty() {
        return Ok(found);
    }
    let keys: Vec<String> = names.keys().map(|name| artist_key(name)).collect();
    let exact: BTreeSet<String> = sqlx::query_scalar(
        "SELECT entity_key FROM entities
         WHERE library_id=$1 AND kind='artist' AND available AND entity_key=ANY($2)",
    )
    .bind(library_id)
    .bind(&keys)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    // A name of signs only is compared as written.
    let new: Vec<(&String, &(String, BTreeSet<String>), String)> = names
        .iter()
        .filter(|(name, _)| !exact.contains(&artist_key(name)))
        .map(|(name, held)| (name, held, name_key(name)))
        .filter(|(_, _, fold)| !fold.is_empty())
        .collect();
    if new.is_empty() {
        return Ok(found);
    }
    let folds: Vec<&str> = new.iter().map(|(_, _, fold)| fold.as_str()).collect();
    type Row = (String, String, Option<String>, Option<String>, i64);
    let rows: Vec<Row> = sqlx::query_as(SAME_KEY)
        .bind(library_id)
        .bind(&folds)
        .fetch_all(&mut *conn)
        .await?;
    let mut existing = HashMap::<String, Vec<Existing>>::new();
    for (key, title, record, mbid, songs) in rows {
        existing
            .entry(name_key(&title))
            .or_default()
            .push(Existing {
                key,
                title,
                record,
                mbid,
                songs,
            });
    }
    let mut first = HashMap::<&str, (&String, &str)>::new();
    for (name, (written, ids), fold) in &new {
        match existing.get(fold) {
            Some(artists) => {
                // Two records under one fold are two artists.
                let records: BTreeSet<&String> =
                    artists.iter().filter_map(|a| a.record.as_ref()).collect();
                let other = |a: &Existing| {
                    let tagged = |mbid: &String| ids.iter().any(|id| id.eq_ignore_ascii_case(mbid));
                    !ids.is_empty() && a.mbid.as_ref().is_some_and(|mbid| !tagged(mbid))
                };
                if records.len() < 2
                    && let Some(artist) = artists.iter().max_by_key(|a| (a.songs, &a.key))
                    && !other(artist)
                {
                    found.insert((*name).clone(), (artist.key.clone(), artist.title.clone()));
                }
            }
            None => {
                let &mut (lower, spelled) = first.entry(fold.as_str()).or_insert((name, written));
                if lower != *name {
                    found.insert((*name).clone(), (artist_key(lower), spelled.to_owned()));
                }
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn an_index_finds_artists_by_their_folded_name() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("spellings_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let library = Uuid::now_v7();
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,'Names','music')")
            .bind(library)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO entities (library_id,entity_key,kind,title,sort_title,display_title)
             SELECT $1,'artist '||n,'artist','Some-Band '||n,'band '||n,'Some-Band '||n
             FROM generate_series(1,5000) n",
        )
        .bind(library)
        .execute(&mut *conn)
        .await?;
        sqlx::query("ANALYZE entities").execute(&mut *conn).await?;
        let asked = [name_key("some band 7")];
        let plan: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN {SAME_KEY}")))
                .bind(library)
                .bind(&asked[..])
                .fetch_all(&mut *conn)
                .await?;
        let plan = plan.join("\n");
        assert!(plan.contains("entities_artist_name_key"), "{plan}");
        let found: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT title FROM ({SAME_KEY}) same"
        )))
        .bind(library)
        .bind(&asked[..])
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(found, [("Some-Band 7".to_owned(),)]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_very_long_name_is_saved_and_not_compared() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("long_name_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let library = Uuid::now_v7();
        sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,'Names','music')")
            .bind(library)
            .execute(&mut *conn)
            .await?;
        // 5,120 signs that PostgreSQL cannot compress away.
        let long: String = (0..80_u32)
            .map(|n| hex::encode(<sha2::Sha256 as sha2::Digest>::digest(n.to_le_bytes())))
            .collect();
        let insert =
            "INSERT INTO entities (library_id,entity_key,kind,title,sort_title,display_title)
             VALUES ($1,$2,'artist',$3,$2,$2)";
        sqlx::query(insert)
            .bind(library)
            .bind("scanned")
            .bind(super::super::plan::bounded(&long))
            .execute(&mut *conn)
            .await?;
        // A name saved another way, longer than the fold compares.
        let other: String = long.chars().rev().take(2_400).collect();
        sqlx::query(insert)
            .bind(library)
            .bind("other")
            .bind(&other)
            .execute(&mut *conn)
            .await?;
        let asked = [name_key(&other)];
        let found: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT title FROM ({SAME_KEY}) same"
        )))
        .bind(library)
        .bind(&asked[..])
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(found, []);
        Ok(())
    }
}
