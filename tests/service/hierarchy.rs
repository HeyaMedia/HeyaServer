use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::support::{Postgres, Service};

#[path = "hierarchy_upstream.rs"]
mod upstream;

async fn fixture(db: &PgPool, library: Uuid, label: &str, count: i32) -> Vec<Uuid> {
    let parents: Vec<Uuid> = sqlx::query_scalar("INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
        SELECT $1,$2||n,'series','Series '||n,'series '||n,'Series '||n FROM generate_series(1,$3) n RETURNING id")
        .bind(library).bind(label).bind(count).fetch_all(db).await.unwrap();
    sqlx::query("INSERT INTO entity_specs(kind,anime,id) SELECT 'series',false,unnest($1::uuid[])")
        .bind(&parents)
        .execute(db)
        .await
        .unwrap();
    let children: Vec<Uuid> = sqlx::query_scalar("INSERT INTO entities(library_id,entity_key,kind,parent_id,title,sort_title,display_title)
        SELECT library_id,entity_key||'-specials','season',id,'Specials','specials','Specials' FROM entities WHERE id=ANY($1) RETURNING id")
        .bind(&parents).fetch_all(db).await.unwrap();
    sqlx::query(
        "INSERT INTO entity_specs(kind,id,season_number) SELECT 'season',unnest($1::uuid[]),0",
    )
    .bind(children)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language,refreshed_at)
        SELECT unnest($1::uuid[]),$2,'ready','en-US',now()")
        .bind(&parents).bind(Uuid::new_v4()).execute(db).await.unwrap();
    parents
}

async fn pending(db: &PgPool, parents: &[Uuid]) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT entity_id FROM entity_metadata WHERE entity_id=ANY($1) AND next_retry_at IS NOT NULL ORDER BY entity_id")
        .bind(parents).fetch_all(db).await.unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn bounded_hierarchy_backfill_without_a_metadata_connection() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let roots = tempfile::tempdir().unwrap();
    let mut ids = Vec::new();
    for (name, enabled) in [("old", "true"), ("disabled", "false")] {
        let root = roots.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let result = service
            .json(&["library", "add", name, "tv", root.to_str().unwrap()])
            .await;
        let library: Uuid = serde_json::from_value(result).unwrap();
        service
            .cli(&["library", "configure", name, "--enrich", enabled])
            .await;
        ids.push(fixture(&db, library, name, if name == "old" { 3 } else { 1 }).await);
    }
    let old = &ids[0];
    let disabled = &ids[1];
    for (queued, total) in [(2, 2), (1, 3), (0, 3)] {
        assert_eq!(
            service
                .json(&["metadata", "backfill", "--library", "old", "--limit", "2"])
                .await,
            json!({"queued":queued})
        );
        assert_eq!(pending(&db, old).await.len(), total);
        assert!(pending(&db, disabled).await.is_empty());
    }
    let retry = old[0];
    sqlx::query(
        "UPDATE entity_metadata SET next_retry_at=NULL,last_error='list_limit' WHERE entity_id=$1",
    )
    .bind(retry)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        service
            .json(&["metadata", "backfill", "--library", "old"])
            .await,
        json!({"queued":0})
    );
    assert!(!pending(&db, old).await.contains(&retry));
    for queued in [1, 0] {
        assert_eq!(
            service
                .json(&["metadata", "backfill", "--library", "old", "--retry-errors"])
                .await,
            json!({"queued":queued})
        );
        assert!(pending(&db, old).await.contains(&retry));
        assert!(pending(&db, disabled).await.is_empty());
    }
    let state: (String, bool, Option<String>) = sqlx::query_as("SELECT match_state,provider_entity_key IS NOT NULL,last_error FROM entity_metadata WHERE entity_id=$1")
        .bind(retry).fetch_one(&db).await.unwrap();
    assert_eq!(state, ("ready".to_owned(), true, None));
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL; creates 400,000 synthetic tracks"]
async fn unmatched_music_hierarchy_scale() {
    let pg = Postgres::with_storage("2g").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let root = tempfile::tempdir().unwrap();
    let library: Uuid = serde_json::from_value(
        service
            .json(&[
                "library",
                "add",
                "large",
                "music",
                root.path().to_str().unwrap(),
            ])
            .await,
    )
    .unwrap();
    service
        .cli(&["library", "configure", "large", "--enrich", "true"])
        .await;
    sqlx::query("WITH artist AS (
        INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title)
        VALUES($1,'artist','artist','Fixture artist','fixture artist','Fixture artist') RETURNING id
      ), details AS (INSERT INTO entity_specs(kind,id) SELECT 'artist',id FROM artist), album AS (
        INSERT INTO entities(library_id,entity_key,kind,parent_id,title,sort_title,display_title)
        SELECT $1,'album','album',id,'Unmatched','unmatched','Unmatched' FROM artist RETURNING id,parent_id
      ) INSERT INTO entity_specs(kind,id,primary_artist_id) SELECT 'album',id,parent_id FROM album")
        .bind(library).execute(&db).await.unwrap();
    sqlx::query("WITH inserted AS (
        INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,parent_id)
        SELECT a.library_id,'track-'||n,'track','Track '||n,'track '||n,'Track '||n,a.id
        FROM entities a CROSS JOIN generate_series(1,400000) n WHERE a.library_id=$1 AND a.kind='album' RETURNING id
      ) INSERT INTO entity_specs(kind,disc_number,id) SELECT 'track',1,id FROM inserted")
        .bind(library).execute(&db).await.unwrap();
    sqlx::raw_sql("ANALYZE entities; ANALYZE entity_metadata; ANALYZE entity_specs")
        .execute(&db)
        .await
        .unwrap();
    let tracks: i64 =
        sqlx::query_scalar("SELECT count(*) FROM entities WHERE library_id=$1 AND kind='track'")
            .bind(library)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(tracks, 400_000);
    for _ in 0..3 {
        assert_eq!(
            service
                .json(&["metadata", "backfill", "--library", "large"])
                .await,
            json!({"queued":0})
        );
    }
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entity_metadata WHERE next_retry_at IS NOT NULL)",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!pending);
}
