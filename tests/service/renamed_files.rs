use std::fs;

use sqlx::PgPool;

use crate::support::{Postgres, Service};

/// Of every present file: its name, title, record and watch mark.
async fn shown(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT regexp_replace(f.path,'^.*/','')||' | '||e.kind||' | record '
           ||coalesce(right(m.provider_entity_key::text,1),'none')
           ||' | watched '||coalesce(p.finished,false)
         FROM library_files f JOIN entity_files x ON x.file_id=f.id
         JOIN entities e ON e.id=x.entity_id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN entity_progress p ON p.entity_id=e.id
         WHERE f.class='primary' AND f.status<>'missing' ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Another program renames files and folders, or puts a better file in the
/// place of an old one. What is watched stays watched, under the same title.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_new_name_with_the_same_number_keeps_marks_and_titles() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let (shows, movies) = (scratch.path().join("shows"), scratch.path().join("movies"));
    let show = shows.join("Night Harbour (2020)");
    let write = |path: std::path::PathBuf, text: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        show.join("Season 01/Night Harbour - S01E01 - Fog HDTV-720p.mkv"),
        "one",
    );
    write(
        show.join("Season 01/Night Harbour - S01E02 - Tide HDTV-720p.mkv"),
        "episode two",
    );
    for (film, text) in [("Low Water", "a"), ("Far Shore", "bb"), ("Old Pier", "ccc")] {
        write(
            movies.join(format!("{film} (2019)/{film} (2019) HDTV-720p.mkv")),
            text,
        );
    }
    let scan = async || {
        for library in ["shows", "movies"] {
            service
                .json(&["library", "scan", library, "--probe-limit", "0"])
                .await;
        }
    };
    service
        .json(&["library", "add", "shows", "tv", shows.to_str().unwrap()])
        .await;
    service
        .json(&[
            "library",
            "add",
            "movies",
            "movies",
            movies.to_str().unwrap(),
        ])
        .await;
    scan().await;
    service.create_account("anna", false).await;
    sqlx::raw_sql(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
             SELECT id,'ready',('00000000-0000-7000-8000-00000000000'||row_number() OVER (ORDER BY title,id))::uuid
             FROM entities WHERE kind IN ('episode','movie')
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key;
         INSERT INTO entity_progress(account_id,entity_id,position,position_unit,finished,play_count)
             SELECT a.id,e.id,0,'ms',true,1 FROM accounts a,entities e
             WHERE e.kind IN ('episode','movie')",
    )
    .execute(&db)
    .await
    .unwrap();
    let before = shown(&db).await;
    assert_eq!(before.len(), 5, "{before:?}");
    let after = |old: &str, new: &str| -> Vec<String> {
        let mut rows: Vec<_> = before.iter().map(|row| row.replace(old, new)).collect();
        rows.sort();
        rows
    };

    // Other words in the names, of episodes and of a film.
    let one = show.join("Season 01/Night Harbour - S01E01 - Fog HDTV-720p.mkv");
    fs::rename(
        &one,
        one.with_file_name("Night Harbour - S01E01 - Fog WEBDL-1080p.mkv"),
    )
    .unwrap();
    let two = show.join("Season 01/Night Harbour - S01E02 - Tide HDTV-720p.mkv");
    fs::rename(
        &two,
        two.with_file_name("Night Harbour - S01E02 - Tide WEBDL-1080p.mkv"),
    )
    .unwrap();
    let film = movies.join("Low Water (2019)/Low Water (2019) HDTV-720p.mkv");
    fs::rename(
        &film,
        film.with_file_name("Low Water (2019) WEBDL-1080p.mkv"),
    )
    .unwrap();
    // A better file in the place of the old one.
    let pier = movies.join("Old Pier (2019)/Old Pier (2019) HDTV-720p.mkv");
    fs::remove_file(&pier).unwrap();
    write(
        pier.with_file_name("Old Pier (2019) WEBDL-1080p.mkv"),
        "a longer and better file",
    );
    let far = movies.join("Far Shore (2019)/Far Shore (2019) HDTV-720p.mkv");
    fs::rename(&far, far.with_file_name("Far Shore (2019) WEBDL-1080p.mkv")).unwrap();
    scan().await;
    assert_eq!(shown(&db).await, after("HDTV-720p", "WEBDL-1080p"), "names");

    // Other folders.
    fs::rename(show.join("Season 01"), show.join("Season 1")).unwrap();
    fs::rename(
        movies.join("Far Shore (2019)"),
        movies.join("Far Shore (2019) [tmdbid-77]"),
    )
    .unwrap();
    scan().await;
    assert_eq!(
        shown(&db).await,
        after("HDTV-720p", "WEBDL-1080p"),
        "folders"
    );

    // The folder of a whole series, with an id behind its name.
    fs::rename(&show, shows.join("Night Harbour (2020) [tvdbid-88]")).unwrap();
    scan().await;
    assert_eq!(
        shown(&db).await,
        after("HDTV-720p", "WEBDL-1080p"),
        "the folder of a series"
    );
    let series: i64 = sqlx::query_scalar("SELECT count(*) FROM tv_series")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(series, 1, "it stays one series");
}
