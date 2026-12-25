use std::{fs, path::Path};

use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service};

/// A short video of its own colour, so that no two files have the same bytes.
async fn video(file: &Path, colour: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let source = format!("color=c={colour}:s=64x48:r=2:d=2");
    ffmpeg(
        &[
            "-f", "lavfi", "-i", &source, "-c:v", "libx264", "-pix_fmt", "yuv420p",
        ],
        file,
    )
    .await;
}

fn moved(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::rename(from, to).unwrap();
}

/// What is available, as `kind title`.
async fn available(db: &PgPool, library: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT e.kind||' '||e.title FROM entities e JOIN libraries l ON l.id=e.library_id
         WHERE l.name=$1 AND e.available ORDER BY 1",
    )
    .bind(library)
    .fetch_all(db)
    .await
    .unwrap()
}

/// No file of these is UHD. A refresh of the item would say so again, so a
/// planted value shows which items a scan refreshed.
async fn plant(db: &PgPool) {
    let done =
        sqlx::query("UPDATE entities SET uhd=true WHERE title IN ('Quiet','Long') AND available")
            .execute(db)
            .await
            .unwrap();
    assert_eq!(done.rows_affected(), 2);
}

async fn planted(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM entities WHERE title IN ('Quiet','Long') AND uhd")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn a_retired_file_refreshes_only_its_own_items() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let films = folder.path().join("films");
    let shows = folder.path().join("shows");
    let extra = films.join("Stays (2000)/Extras/Making of.mp4");
    video(&films.join("Stays (2000)/Stays (2000).mp4"), "red").await;
    video(&extra, "green").await;
    video(&films.join("Leaves (2001)/Leaves (2001).mp4"), "blue").await;
    video(&films.join("Quiet (2002)/Quiet (2002).mp4"), "yellow").await;
    let pair = shows.join("Brief/Season 01/Brief - S01E01E02.mkv");
    video(&pair, "white").await;
    video(&shows.join("Long/Season 01/Long - S01E01.mkv"), "gray").await;
    for (name, kind, root) in [("films", "movies", &films), ("shows", "tv", &shows)] {
        service
            .cli(&["library", "add", name, kind, root.to_str().unwrap()])
            .await;
        service.cli(&["library", "scan", name]).await;
    }
    let all_films = ["movie Leaves", "movie Quiet", "movie Stays"];
    assert_eq!(available(&db, "films").await, all_films);
    let all_shows = available(&db, "shows").await;
    assert_eq!(all_shows.len(), 7, "{all_shows:?}");

    // A root that does not answer takes nothing away.
    let away = folder.path().join("away");
    fs::rename(&films, &away).unwrap();
    service
        .cli_result(&["library", "scan", "films"], false)
        .await;
    assert_eq!(available(&db, "films").await, all_films);
    let missing: i64 =
        sqlx::query_scalar("SELECT count(*) FROM library_files WHERE status='missing'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(missing, 0);
    fs::rename(&away, &films).unwrap();
    service.cli(&["library", "scan", "films"]).await;

    // An extra that is renamed.
    plant(&db).await;
    moved(&extra, &films.join("Stays (2000)/Extras/Behind.mp4"));
    service.cli(&["library", "scan", "films"]).await;
    assert_eq!(available(&db, "films").await, all_films);
    assert_eq!(planted(&db).await, 2);

    // A film that is renamed keeps its film.
    moved(
        &films.join("Stays (2000)/Stays (2000).mp4"),
        &films.join("Stays (2000)/Stays (2000) - cut.mp4"),
    );
    service.cli(&["library", "scan", "films"]).await;
    assert_eq!(available(&db, "films").await, all_films);
    assert_eq!(planted(&db).await, 2);

    // The only file of a film becomes no film's source.
    moved(
        &films.join("Leaves (2001)/Leaves (2001).mp4"),
        &films.join("Extras/Leaves.mp4"),
    );
    service.cli(&["library", "scan", "films"]).await;
    assert_eq!(
        available(&db, "films").await,
        ["movie Quiet", "movie Stays"]
    );
    assert_eq!(planted(&db).await, 2);

    // One file of two episodes, and the last file of its show.
    moved(&pair, &shows.join("Brief/Extras/Clip.mkv"));
    service.cli(&["library", "scan", "shows"]).await;
    let left = available(&db, "shows").await;
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(left.contains(&"series Long".to_owned()), "{left:?}");
    assert_eq!(planted(&db).await, 2);
}
