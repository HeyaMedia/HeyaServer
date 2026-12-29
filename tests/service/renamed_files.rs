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
         LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=e.id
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
         INSERT INTO account_items(account_id,entity_id,position,position_unit,finished,play_count)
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
    let series: i64 = sqlx::query_scalar("SELECT count(*) FROM entity_specs WHERE kind='series'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(series, 1, "it stays one series");
}

/// HeyArr puts one of two copies of an episode into its trash folder and may
/// bring it back. The marks belong to the episode, whichever copy was played.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn an_episode_that_loses_one_of_two_copies_keeps_its_marks() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let season = scratch.path().join("Night Harbour (2020)/Season 01");
    fs::create_dir_all(&season).unwrap();
    let copy = |n: u32, from: &str| season.join(format!("Night Harbour - S01E{n:02} {from}.mkv"));
    for n in [1, 2] {
        for from in ["HDTV-720p", "WEBDL-1080p"] {
            fs::write(copy(n, from), format!("{n} {from}")).unwrap();
        }
    }
    let root = scratch.path().to_str().unwrap();
    service.json(&["library", "add", "shows", "tv", root]).await;
    let scan = async || {
        service
            .json(&["library", "scan", "shows", "--probe-limit", "0"])
            .await
    };
    scan().await;
    service.create_account("anna", false).await;
    // The first is watched, the second half watched. Both were played from
    // the copy that goes.
    sqlx::raw_sql(
        "INSERT INTO account_items(account_id,entity_id,position,position_unit,finished,play_count,preferred_file_id)
             SELECT a.id,t.id,CASE t.episode_number WHEN 1 THEN 0 ELSE 754000 END,'ms',
                    t.episode_number=1,1,f.id
             FROM accounts a,entity_specs t JOIN entity_files x ON t.kind='episode' AND x.entity_id=t.id
             JOIN library_files f ON f.id=x.file_id AND f.path LIKE '%HDTV-720p.mkv'",
    )
    .execute(&db)
    .await
    .unwrap();
    let marks = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT t.episode_number||' finished '||p.finished||' at '||p.position||', copies '
               ||(SELECT count(*) FROM entity_files x JOIN library_files f ON f.id=x.file_id
                  WHERE x.entity_id=t.id AND f.status<>'missing')||', shown '||e.available
             FROM account_items p JOIN entity_specs t ON p.position_unit IS NOT NULL AND t.kind='episode' AND t.id=p.entity_id
             JOIN entities e ON e.id=t.id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let with = |copies: u32| {
        [
            format!("1 finished true at 0, copies {copies}, shown true"),
            format!("2 finished false at 754000, copies {copies}, shown true"),
        ]
    };
    assert_eq!(marks().await, with(2));

    let trash = scratch
        .path()
        .join(".heya-trash/7/Night Harbour (2020)/Season 01");
    fs::create_dir_all(&trash).unwrap();
    let aside = |n: u32| trash.join(copy(n, "HDTV-720p").file_name().unwrap());
    for n in [1, 2] {
        fs::rename(copy(n, "HDTV-720p"), aside(n)).unwrap();
    }
    scan().await;
    assert_eq!(marks().await, with(1), "one copy is in the trash");
    let seen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM library_files WHERE path LIKE '%heya-trash%'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(seen, 0, "the trash is no part of the library");

    for n in [1, 2] {
        fs::rename(aside(n), copy(n, "HDTV-720p")).unwrap();
    }
    scan().await;
    assert_eq!(marks().await, with(2), "the copy is back");
}
