//! Keep the new and coming releases of every artist, from the metadata that is
//! saved already. A page over all artists cannot open a document for each.
use super::documents;
use anyhow::Result;
use chrono::{Days, NaiveDate, Utc};
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// Clients are told to read this again.
const ADDRESS: &str = "/v1/music/releases";
/// How far back releases are kept. The page shows less, so that nothing is
/// missing on its last day.
const KEPT: Days = Days::new(100);
/// Artists read before the changes are saved.
const PAGE: i64 = 200;
const REST: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct Releases {
    ids: Vec<Uuid>,
    kinds: Vec<String>,
    titles: Vec<String>,
    dates: Vec<NaiveDate>,
    covers: Vec<Option<String>>,
}

impl Releases {
    fn read(document: &Value, since: NaiveDate) -> Self {
        let mut found = Self::default();
        let groups = document["display_links"]["discography"].as_array();
        for group in groups.into_iter().flatten() {
            let Some(kind @ ("Album" | "EP" | "Single")) = group["type"].as_str() else {
                continue;
            };
            for item in group["items"].as_array().into_iter().flatten() {
                let (Some(id), Some(title), Some(date)) = (
                    item["id"].as_str().and_then(|id| id.parse().ok()),
                    item["title"].as_str(),
                    // A year alone does not tell whether it is new.
                    item["date"].as_str().and_then(|date| date.parse().ok()),
                ) else {
                    continue;
                };
                if date < since || found.ids.contains(&id) {
                    continue;
                }
                found.ids.push(id);
                found.kinds.push(kind.to_owned());
                found.titles.push(title.to_owned());
                found.dates.push(date);
                found.covers.push(item["cover"].as_str().map(str::to_owned));
            }
        }
        found
    }
}

pub async fn run(pool: &PgPool) {
    loop {
        match round(pool).await {
            Ok(0) => {}
            Ok(artists) => tracing::info!(artists, "read the new releases of artists"),
            Err(error) => tracing::warn!(%error, "could not read the new releases of artists"),
        }
        tokio::time::sleep(REST).await;
    }
}

/// Read the artists whose saved metadata is another than last time.
async fn round(pool: &PgPool) -> Result<usize> {
    let since = Utc::now().date_naive() - KEPT;
    let mut changed = sqlx::query("DELETE FROM artist_releases WHERE released_on<$1")
        .bind(since)
        .execute(pool)
        .await?
        .rows_affected()
        > 0;
    let mut after = Uuid::nil();
    let mut read = 0;
    loop {
        let page: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT e.id,m.document_key FROM entity_metadata m
             JOIN entities e ON e.id=m.entity_id AND e.kind='artist' AND e.available
             LEFT JOIN steps r ON r.family='releases' AND r.entity_id=e.id
             WHERE m.kind='artist' AND m.match_state='ready' AND m.document_key IS NOT NULL
               AND r.document_key IS DISTINCT FROM m.document_key AND e.id>$1
             ORDER BY e.id LIMIT $2",
        )
        .bind(after)
        .bind(PAGE)
        .fetch_all(pool)
        .await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = *last;
        let mut tx = pool.begin().await?;
        for (artist, key) in &page {
            // A document that is replaced at this moment is read next time.
            let Ok(document) = documents::document(key).await else {
                continue;
            };
            let found = Releases::read(&document, since);
            changed |= sqlx::query(
                "DELETE FROM artist_releases WHERE artist_id=$1 AND release_id<>ALL($2)",
            )
            .bind(artist)
            .bind(&found.ids)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                > 0;
            if !found.ids.is_empty() {
                changed |= sqlx::query(
                    "INSERT INTO artist_releases AS r (artist_id,release_id,kind,title,released_on,cover)
                     SELECT $1,* FROM unnest($2::uuid[],$3::text[],$4::text[],$5::date[],$6::text[])
                     ON CONFLICT (artist_id,release_id) DO UPDATE SET kind=excluded.kind,
                         title=excluded.title,released_on=excluded.released_on,cover=excluded.cover
                     WHERE (r.kind,r.title,r.released_on,r.cover) IS DISTINCT FROM
                         (excluded.kind,excluded.title,excluded.released_on,excluded.cover)",
                )
                .bind(artist)
                .bind(&found.ids)
                .bind(&found.kinds)
                .bind(&found.titles)
                .bind(&found.dates)
                .bind(&found.covers)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0;
            }
            sqlx::query(
                "INSERT INTO steps(family,entity_id,document_key) VALUES ('releases',$1,$2)
                 ON CONFLICT (entity_id) WHERE family='releases' DO UPDATE SET document_key=excluded.document_key",
            )
            .bind(artist)
            .bind(key)
            .execute(&mut *tx)
            .await?;
            read += 1;
        }
        tx.commit().await?;
    }
    if changed {
        let mut tx = pool.begin().await?;
        crate::library::music_collections::tell(&mut tx, ADDRESS).await?;
        tx.commit().await?;
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_dated_new_releases_are_kept() {
        let id = Uuid::from_u128;
        let document = json!({"display_links":{"discography":[
            {"type":"Album","total":4,"items":[
                {"id":id(1),"title":"To Come","date":"2027-02-05","cover":"https://example.org/1"},
                {"id":id(2),"title":"New","date":"2026-12-01"},
                {"id":id(3),"title":"Only a Year","date":"2026"},
                {"id":id(4),"title":"Old","date":"2020-01-01"}]},
            {"type":"Broadcast","total":1,"items":[
                {"id":id(5),"title":"On Air","date":"2026-12-01"}]}]}});
        let found = Releases::read(&document, "2026-10-01".parse().unwrap());
        assert_eq!(found.titles, ["To Come", "New"]);
        assert_eq!(
            found.covers,
            [Some("https://example.org/1".to_owned()), None]
        );
        assert!(Releases::read(&json!({}), NaiveDate::MIN).ids.is_empty());
    }
}
