//! Which songs are explicit, for the accounts of children.
//!
//! The metadata service says it with the record of a song, and a song can say it
//! in its own name. A record is read again only when it changes, so a round over
//! all songs asks for the marks alone, once a week. The server setting
//! `explicit_round` holds the last song done, then `done`.
use anyhow::Result;
use heya_metadata_client::Client;
use sqlx::{PgExecutor, PgPool};
use std::{collections::HashSet, time::Duration};
use uuid::Uuid;

const MARKER: &str = "explicit_round";
const BATCH: i64 = 500;

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let mut failed = 0;
    loop {
        let wait = match step(pool, client).await {
            Ok(true) => {
                failed = 0;
                1
            }
            Ok(false) => 3600,
            Err(error) => {
                tracing::warn!(%error, "could not read which songs are explicit");
                failed += 1;
                if failed < 5 { 60 } else { 900 }
            }
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Of these songs, the marked ones are explicit by this source, and no others.
pub(super) async fn set(
    db: impl PgExecutor<'_>,
    songs: &[Uuid],
    marked: &[Uuid],
    source: &str,
) -> sqlx::Result<()> {
    sqlx::query("SELECT set_explicit($1,$2,$3)")
        .bind(songs)
        .bind(marked)
        .bind(source)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    record: Option<Uuid>,
    named: bool,
}

async fn step(pool: &PgPool, client: &Client) -> Result<bool> {
    let saved: Option<(String, bool)> = sqlx::query_as(
        "SELECT value,updated_at<now()-interval '7 days' FROM config
         WHERE account_id IS NULL AND key=$1",
    )
    .bind(MARKER)
    .fetch_optional(pool)
    .await?;
    let after = match saved {
        Some((place, false)) if place == "done" => return Ok(false),
        Some((place, _)) => Uuid::parse_str(&place).unwrap_or_default(),
        None => Uuid::nil(),
    };
    let songs: Vec<Song> = sqlx::query_as(
        // The songs first: joined as a whole, each step read the records of all
        // songs before them.
        r"WITH e AS MATERIALIZED (SELECT id,title FROM entities
              WHERE id>$1 AND kind='track' ORDER BY id LIMIT $2)
          SELECT e.id,m.provider_entity_key AS record,
                 e.title ~* '[(\[][^)\]]*\mexplicit\M' AS named
          FROM e LEFT JOIN entity_metadata m
            ON m.entity_id=e.id AND m.match_state='ready'
          ORDER BY e.id",
    )
    .bind(after)
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    let place = match songs.last() {
        Some(last) => {
            let mut records: Vec<Uuid> = songs.iter().filter_map(|song| song.record).collect();
            records.sort_unstable();
            records.dedup();
            let explicit: HashSet<Uuid> = match records.is_empty() {
                true => HashSet::new(),
                false => client.explicit(records).await?.into_iter().collect(),
            };
            let ids: Vec<Uuid> = songs.iter().map(|song| song.id).collect();
            let by = |marked: &dyn Fn(&Song) -> bool| -> Vec<Uuid> {
                songs
                    .iter()
                    .filter(|song| marked(song))
                    .map(|song| song.id)
                    .collect()
            };
            let record = by(&|song| song.record.is_some_and(|record| explicit.contains(&record)));
            let mut tx = pool.begin().await?;
            set(&mut *tx, &ids, &record, "record").await?;
            set(&mut *tx, &ids, &by(&|song| song.named), "name").await?;
            tx.commit().await?;
            last.id.to_string()
        }
        None => {
            // An album may have lost its last clean song.
            sqlx::query(
                "SELECT set_album_ages(array_agg(DISTINCT parent_id)) FROM entities
                 WHERE kind='track' AND min_age>=18",
            )
            .execute(pool)
            .await?;
            "done".into()
        }
    };
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(MARKER)
    .bind(place)
    .execute(pool)
    .await?;
    Ok(!songs.is_empty())
}
