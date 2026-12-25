//! Catch up with merges of credited artists that the change feed never gave
//! the kept credits, such as those from before a catalog reset. The service
//! is asked about every record that kept credits name, and only a redirect
//! that it gives changes one. Nothing goes by name.

use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use heya_metadata_client::{
    Client, Uuid,
    api::{Batch, BatchStatus, Change, Known},
};
use sqlx::PgPool;

use super::{artists_merged, ends};

/// As many as one request of the service takes.
const TOGETHER: usize = 100;
/// A kept record can have been merged in its turn.
const ROUNDS: usize = 5;
const EXAMPLES: usize = 10;

/// An artist record that kept credits name.
#[derive(sqlx::FromRow)]
struct Named {
    record: Uuid,
    name: String,
    credits: i64,
}

#[derive(Default)]
struct Answers {
    /// The redirects that the service gave.
    merged: Vec<Change>,
    /// Records that it removed or does not know. Nothing says where their
    /// credits belong, so they stay.
    removed: usize,
    unknown: usize,
}

impl Answers {
    fn take(&mut self, statuses: Vec<BatchStatus>) {
        for status in statuses {
            match (status.state.as_str(), status.target) {
                ("redirect", Some(target)) if target != status.id => self.merged.push(Change {
                    seq: 0,
                    entity_id: status.id,
                    language: String::new(),
                    revision: 0,
                    action: "redirect".into(),
                    target: Some(target),
                }),
                ("deleted", _) => self.removed += 1,
                ("unknown", _) => self.unknown += 1,
                _ => {}
            }
        }
    }
}

async fn named(pool: &PgPool) -> sqlx::Result<Vec<Named>> {
    sqlx::query_as(
        "SELECT artist_record AS record,min(name) AS name,count(*) AS credits
         FROM artist_credits WHERE artist_record IS NOT NULL
         GROUP BY artist_record ORDER BY credits DESC,record",
    )
    .fetch_all(pool)
    .await
}

async fn ask(client: &Client, records: &[Named]) -> Result<Answers> {
    let mut answers = Answers::default();
    for chunk in records.chunks(TOGETHER) {
        let batch = Batch {
            language: None,
            items: chunk
                .iter()
                .map(|named| Known {
                    id: named.record,
                    language: None,
                    revision: None,
                })
                .collect(),
        };
        answers.take(client.batch(&batch).await?);
    }
    Ok(answers)
}

/// What the service says of the records that kept credits name, as lines. With
/// `apply` the credits of merged records get the record that is kept.
pub(super) async fn follow(pool: &PgPool, client: &Client, apply: bool) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut asked = BTreeSet::new();
    for round in 0..ROUNDS {
        let mut records = named(pool).await?;
        // Later rounds ask only about the records that credits were moved to.
        records.retain(|named| asked.insert(named.record));
        if records.is_empty() {
            break;
        }
        let answers = ask(client, &records).await?;
        let ends = ends(&answers.merged);
        let merged: Vec<&Named> = records
            .iter()
            .filter(|named| ends.contains_key(&named.record))
            .collect();
        if round == 0 || !merged.is_empty() {
            lines.push(format!(
                "{} artist records asked: {} merged ({} credits), {} removed, {} unknown",
                records.len(),
                merged.len(),
                merged.iter().map(|named| named.credits).sum::<i64>(),
                answers.removed,
                answers.unknown,
            ));
            lines.extend(merged.iter().take(EXAMPLES).map(|named| {
                format!(
                    "{}\t{} -> {}\t{} credits",
                    named.name, named.record, ends[&named.record], named.credits
                )
            }));
        }
        if !apply || merged.is_empty() {
            break;
        }
        artists_merged(pool, &answers.merged).await?;
    }
    ensure!(!lines.is_empty(), "no kept credit names an artist record");
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::post};

    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn kept_credits_follow_the_redirects_of_the_service() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("merged_test").await;
        crate::db::migrate(&pool).await?;
        let [old, kept, gone] = [1, 2, 3].map(Uuid::from_u128);
        sqlx::query(
            "WITH item AS (
                 INSERT INTO libraries(name,kind) VALUES('music','music') RETURNING id
             ), artist AS (
                 INSERT INTO entities(library_id,kind,title,display_title,sort_title,entity_key)
                 SELECT id,'artist','a','a','a','a' FROM item
                 RETURNING id
             ), read AS (
                 INSERT INTO artist_credit_reads(record,entity_id)
                 SELECT $1,id FROM artist RETURNING record
             )
             INSERT INTO artist_credits(record,position,artist_record,name,featured)
             SELECT record,n,a,'name',false FROM read, unnest($2::uuid[])
                 WITH ORDINALITY a(a,n)",
        )
        .bind(Uuid::from_u128(9))
        .bind(vec![old, gone])
        .execute(&pool)
        .await?;

        let answer = move |Json(batch): Json<Batch>| async move {
            let statuses: Vec<BatchStatus> = batch
                .items
                .iter()
                .map(|known| BatchStatus {
                    id: known.id,
                    state: match known.id {
                        id if id == old => "redirect",
                        id if id == gone => "deleted",
                        _ => "changed",
                    }
                    .into(),
                    language: None,
                    revision: None,
                    target: (known.id == old).then_some(kept),
                })
                .collect();
            Json(statuses)
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route("/v1/batch", post(answer));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = Client::new(&origin, "fixture-token")?;
        let records = || async {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT artist_record FROM artist_credits ORDER BY position",
            )
            .fetch_all(&pool)
            .await
        };

        let lines = follow(&pool, &client, false).await?;
        assert!(lines[0].starts_with("2 artist records asked: 1 merged (1 credits), 1 removed"));
        assert_eq!(records().await?, [old, gone]);
        follow(&pool, &client, true).await?;
        assert_eq!(records().await?, [kept, gone]);
        Ok(())
    }
}
