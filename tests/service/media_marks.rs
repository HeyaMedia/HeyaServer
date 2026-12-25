use super::support::{Postgres, Service};

/// The quoted words between `start` and the next `end` in `text`.
fn quoted(text: &str, start: &str, end: char) -> Vec<String> {
    let from = text.find(start).expect("the list") + start.len();
    let list = &text[from..from + text[from..].find(end).expect("the end of the list")];
    list.split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// A query that names a tag that the partial index lacks cannot use it, and
/// reads all the details of all files instead.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_index_of_media_marks_holds_every_dolby_vision_tag() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    Service::new(url).cli(&["migrate"]).await;
    let index: String =
        sqlx::query_scalar("SELECT pg_get_indexdef('library_files_details_media_marks'::regclass)")
            .fetch_one(&db)
            .await
            .unwrap();
    let source = include_str!("../../src/library/probe.rs");
    let from = source
        .find("macro_rules! dolby_vision_tags")
        .expect("the macro");
    let named = quoted(&source[from..], "() => {", '}');
    let held = quoted(&index, "(value = ANY (ARRAY[", ']');
    assert_eq!(held, named, "{index}");
}
