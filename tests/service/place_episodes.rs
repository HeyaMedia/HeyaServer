//! `library place-episodes`: files whose numbers count a double episode twice.

use std::fs;

use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Postgres, Service};

/// Each file: the number in its name, the episode it is at, and its part.
async fn places(db: &PgPool) -> Vec<(String, i32, i32)> {
    sqlx::query_as(
        "SELECT substring(f.path FROM 'E[0-9]+'),t.episode_number,x.part_number
         FROM library_files f JOIN entity_files x ON x.file_id=f.id
         JOIN entity_specs t ON t.kind='episode' AND t.id=x.entity_id ORDER BY 1,2",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// The numbers in the names of the files at the watched episodes.
async fn watched(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT substring(f.path FROM 'E[0-9]+') FROM account_items p
         JOIN entity_files x ON p.position_unit IS NOT NULL AND x.entity_id=p.entity_id
         JOIN library_files f ON f.id=x.file_id WHERE p.finished ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn files_go_to_the_listed_episodes_and_take_their_marks_along() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let folder = scratch.path().join("Night Harbour (2020)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    for n in 1..=4 {
        let name = format!("Night Harbour (2020) - S01E0{n}.mkv");
        fs::write(folder.join(name), format!("video {n}")).unwrap();
    }
    let root = scratch.path().to_str().unwrap();
    service.json(&["library", "add", "shows", "tv", root]).await;
    let scan = ["library", "scan", "shows", "--probe-limit", "0"];
    service.json(&scan).await;
    service.create_account("anna", false).await;
    sqlx::query(
        "INSERT INTO account_items(continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position,position_unit,finished,play_count)
         SELECT false,now(),now(),false,false,a.id,t.id,0,'ms',true,1 FROM accounts a JOIN entity_specs t ON t.kind='episode' AND true WHERE t.episode_number>1",
    )
    .execute(&db)
    .await
    .unwrap();
    let before = places(&db).await;
    let own = |name: &str, episode, part| (name.to_owned(), episode, part);
    assert_eq!(before[3], own("E04", 4, 1));

    // The first episode is in two files, so the others are one number back.
    let files: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM library_files ORDER BY path")
        .fetch_all(&db)
        .await
        .unwrap();
    let list = format!(
        "{}\t1\t1\t2\n{}\t1\t2\n{}\t1\t3",
        files[1].0, files[2].0, files[3].0
    );
    let command = ["library", "place-episodes"];
    service.cli_input(&command, &list).await;
    assert_eq!(places(&db).await, before);

    let command = ["library", "place-episodes", "--apply"];
    service.cli_input(&command, &list).await;
    let moved = [
        own("E01", 1, 1),
        own("E02", 1, 2),
        own("E03", 2, 1),
        own("E04", 3, 1),
    ];
    assert_eq!(places(&db).await, moved);
    assert_eq!(watched(&db).await, ["E01", "E02", "E03", "E04"]);

    // A scan keeps what the list said.
    service.json(&scan).await;
    assert_eq!(places(&db).await, moved);
    assert_eq!(watched(&db).await, ["E01", "E02", "E03", "E04"]);

    let command = ["library", "place-episodes", "--undo", "--apply"];
    service.cli_input(&command, &list).await;
    assert_eq!(places(&db).await, before);
    assert_eq!(watched(&db).await, ["E02", "E03", "E04"]);
    service.json(&scan).await;
    assert_eq!(places(&db).await, before);
}
