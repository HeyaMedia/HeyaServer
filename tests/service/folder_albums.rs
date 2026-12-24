//! One folder of songs with mixed release IDs is one album. Two albums of one
//! title in two folders stay two.

use std::fs;
use std::path::Path;

use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service};

const ONE: &str = "3f2b9c64-5d1a-4f7e-9a21-8c0d6e5b4a10";
const OTHER: &str = "9d7e1a52-0c3b-4b86-a4f9-2e6c8b1d7f35";
/// A store number that a tagger wrapped as a MusicBrainz ID.
const PADDED: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbb105816292";
const PADDED_OTHER: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbb290851472";

async fn song(folder: &Path, album: &str, year: u16, track: u8, group: Option<&str>) {
    fs::create_dir_all(folder).unwrap();
    let mut tags = vec![
        format!("title=Song {track}"),
        "artist=Folder Artist".to_owned(),
        format!("album={album}"),
        format!("date={year}"),
        format!("track={track}"),
    ];
    if let Some(group) = group {
        tags.push(format!("MUSICBRAINZ_RELEASEGROUPID={group}"));
    }
    let mut args = vec!["-f", "lavfi", "-i", "sine=440", "-t", "1"];
    for tag in &tags {
        args.extend(["-metadata", tag]);
    }
    ffmpeg(
        &args,
        &folder.join(format!("{track:02} - Song {track}.flac")),
    )
    .await;
}

async fn albums(db: &PgPool) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT a.title,count(t.id) FROM entities a
         JOIN entities t ON t.parent_id=a.id AND t.available
         WHERE a.kind='album' AND a.available GROUP BY a.id ORDER BY 1,2",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn one_folder_is_one_album() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("Music");
    let mixed = root.join("Folder Artist/Mixed (2020)");
    for (track, group) in [
        (1, Some(ONE)),
        (2, Some(PADDED)),
        (3, None),
        (4, Some(OTHER)),
    ] {
        song(&mixed, "Mixed", 2020, track, group).await;
    }
    // Albums of one title, each known by its store number.
    for (folder, album, year, number) in [
        ("Freaks (2004)", "Freaks", 2004, 11111),
        ("Freaks (2020)", "Freaks", 2020, 22222),
        ("Single - 2004 - X", "X", 2004, 33333),
        ("Album - 2004 - X", "X", 2004, 44444),
    ] {
        let number = format!("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbb{number}");
        let folder = root.join("Folder Artist").join(folder);
        song(&folder, album, year, 1, Some(&number)).await;
    }
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "folders", "music", path])
        .await;
    service
        .json(&["library", "scan", "folders", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "folders", "--limit", "10"])
        .await;
    let expected = |mixed| {
        vec![
            ("Freaks".to_owned(), 1),
            ("Freaks".to_owned(), 1),
            ("Mixed".to_owned(), mixed),
            ("X".to_owned(), 1),
            ("X".to_owned(), 1),
        ]
    };
    assert_eq!(albums(&db).await, expected(4));
    // Songs that come later go to the album of the folder, whatever they say,
    // and a later scan parts nothing.
    song(&mixed, "Mixed", 2020, 5, Some(PADDED_OTHER)).await;
    song(&mixed, "Mixed", 2020, 6, None).await;
    service.json(&["library", "scan", "folders"]).await;
    service
        .json(&["library", "probe", "folders", "--limit", "10"])
        .await;
    assert_eq!(albums(&db).await, expected(6));
}
