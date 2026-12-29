//! How the pictures of many titles are prepared: in few jobs, each title once,
//! also after the server stopped at any place.
use sqlx::PgPool;

use super::support::{Postgres, Service, eventually};

/// Each title with how many jobs name it, and the number of jobs.
async fn jobs(db: &PgPool) -> (Vec<(String, i64)>, i64) {
    let titles = sqlx::query_as(
        "WITH named AS (
             SELECT args->>'item_id' AS id FROM river_job WHERE kind='artwork_warm'
             UNION ALL SELECT m->>'item_id' FROM river_job,jsonb_array_elements(args->'more') m
             WHERE kind='artwork_warm')
         SELECT e.title,(SELECT count(*) FROM named n WHERE n.id=e.id::text) FROM entities e ORDER BY 1",
    );
    let count = sqlx::query_scalar("SELECT count(*) FROM river_job WHERE kind='artwork_warm'");
    (
        titles.fetch_all(db).await.unwrap(),
        count.fetch_one(db).await.unwrap(),
    )
}

/// Runs a worker until its walk through all titles ended and no job is due.
async fn walk(service: &Service, db: &PgPool) {
    let worker = service.start("worker").await;
    eventually("the artwork walk ended", async || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM config WHERE key='artwork_position'
                 AND value::jsonb->'after'='null')
             AND NOT EXISTS (SELECT FROM river_job WHERE kind='artwork_warm'
                 AND state IN ('available','running','pending'))",
        )
        .fetch_one(db)
        .await
        .unwrap()
        .then_some(())
    })
    .await;
    worker.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn many_titles_take_few_jobs_and_each_only_once() {
    let postgres = Postgres::start().await;
    let (url, db) = postgres.database("backend").await;
    let mut service = Service::new(url);
    // No picture can be fetched.
    service.setting("HEYA_OFFLINE", "true");
    service.cli(&["migrate"]).await;
    let sorted: bool = sqlx::query_scalar(
        "SELECT 'fastupdate=off'=ANY(reloptions) FROM pg_class WHERE relname='river_job_args_index'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(sorted);
    sqlx::raw_sql(
        "INSERT INTO libraries(name,kind) VALUES('films','movies');
         INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,changed_at)
         SELECT l.id,'film-'||n,'movie','Film '||n,'film '||n,'Film '||n,now()-interval '2 hours'
         FROM libraries l,generate_series(10,49) n;
         INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value)
         SELECT 'detail',0,id,'artwork_poster','https://image.tmdb.org/t/p/w342/none.jpg' FROM entities
         WHERE title='Film 20'",
    )
    .execute(&db)
    .await
    .unwrap();
    service.account("viewer", "films").await;

    walk(&service, &db).await;
    let (titles, count) = jobs(&db).await;
    assert_eq!(titles.len(), 40);
    for (title, times) in titles {
        // The one whose picture failed has one job more, of its own and later.
        assert_eq!(times, if title == "Film 20" { 2 } else { 1 }, "{title}");
    }
    assert!(count <= 10, "{count}");
    let later: Vec<(String, bool)> = sqlx::query_as(
        "SELECT e.title,j.args ? 'more' FROM river_job j JOIN entities e ON e.id::text=j.args->>'item_id'
         WHERE j.kind='artwork_warm' AND j.state='scheduled'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(later, [("Film 20".to_owned(), false)]);

    // Even without its place it does nothing again.
    sqlx::query("DELETE FROM config WHERE key='artwork_position'")
        .execute(&db)
        .await
        .unwrap();
    walk(&service, &db).await;
    assert_eq!(jobs(&db).await.1, count);
}
