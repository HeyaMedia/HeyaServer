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

    // The store numbers told the albums apart, and are stored as no IDs.
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM entities_details WHERE key LIKE 'musicbrainz%' ORDER BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(
        ids.iter().all(|id| id == ONE || id == OTHER),
        "stored: {ids:?}"
    );
    // The SQL rule is the rule of the Rust code.
    for (value, real) in [
        (ONE, true),
        (PADDED, false),
        ("eeeeeeee-eeee-eeee-eeee-eee000001234", false),
        ("dddddddd-bbbb-aaaa-9999-999999999999", false),
        ("00000000-0000-0000-0000-000000000000", false),
        // A real ID of an old version, and one that only starts evenly.
        ("aaaaaaaa-1b2c-3d4e-5f60-718293a4b5c6", true),
        ("not an id", false),
    ] {
        let found: bool = sqlx::query_scalar("SELECT tag_mbid($1) IS NOT NULL")
            .bind(value)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(found, real, "{value}");
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_name_written_in_two_ways_is_one_artist() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("Music");
    let tagged = async |folder: &str, artist: &str, track: u8| {
        let folder = root.join(folder);
        fs::create_dir_all(&folder).unwrap();
        let tags = [
            format!("title=Song {track}"),
            format!("artist={artist}"),
            format!("album={folder}", folder = folder.display()),
            format!("track={track}"),
        ];
        let mut args = vec!["-f", "lavfi", "-i", "sine=440", "-t", "1"];
        for tag in &tags {
            args.extend(["-metadata", tag]);
        }
        ffmpeg(&args, &folder.join(format!("{track:02}.flac"))).await;
    };
    // Two spellings in one scan, then a third in a later one.
    tagged("a", "Dr. Phunk", 1).await;
    tagged("b", "Dr Phunk", 2).await;
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "names", "music", path])
        .await;
    for round in 0..2 {
        if round == 1 {
            tagged("c", "DR  PHUNK!", 3).await;
        }
        service
            .json(&["library", "scan", "names", "--probe-limit", "0"])
            .await;
        service
            .json(&["library", "probe", "names", "--limit", "10"])
            .await;
        let artists: Vec<i64> = sqlx::query_scalar(
            "SELECT count(a.id) FROM entities r JOIN entities a ON a.parent_id=r.id AND a.available
             WHERE r.kind='artist' AND r.available GROUP BY r.id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(artists, [2 + round], "one artist holds every album");
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn an_album_joined_from_two_folders_stays_one() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("Music");
    let folders = root.join("Folder Artist");
    song(&folders.join("Album - 2004 - Y"), "Y", 2004, 1, None).await;
    song(&folders.join("Y"), "Y", 2005, 2, None).await;
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "apart", "music", path])
        .await;
    service
        .json(&["library", "scan", "apart", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "apart", "--limit", "10"])
        .await;
    assert_eq!(
        albums(&db).await,
        [("Y".to_owned(), 1), ("Y".to_owned(), 1)]
    );
    // Join them as the maintenance join does, and mark the album that stays.
    for statement in [
        "CREATE TABLE kept AS SELECT id FROM entities WHERE kind='album' ORDER BY id LIMIT 1",
        "UPDATE entities SET parent_id=(SELECT id FROM kept) WHERE kind='track'",
        "DELETE FROM entities WHERE kind='album' AND id<>(SELECT id FROM kept)",
        "INSERT INTO entities_details(entity_id,key,ordinal,value)
             SELECT id,'joined_folders',0,'1' FROM kept",
    ] {
        sqlx::query(statement).execute(&db).await.unwrap();
    }
    for _ in 0..2 {
        service
            .json(&["library", "scan", "apart", "--reprobe"])
            .await;
        service
            .json(&["library", "probe", "apart", "--limit", "10"])
            .await;
        assert_eq!(albums(&db).await, [("Y".to_owned(), 2)]);
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn two_entries_of_one_record_are_joined() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("Music");
    for (folder, artist) in [
        ("a", "Alpha"),
        ("b", "Beta"),
        ("c", "Gamma"),
        ("d", "Delta"),
    ] {
        let folder = root.join(folder);
        fs::create_dir_all(&folder).unwrap();
        let artist = format!("artist={artist}");
        let album = format!("album={artist}");
        let args = [
            "-f",
            "lavfi",
            "-i",
            "sine=440",
            "-t",
            "1",
            "-metadata",
            &artist,
            "-metadata",
            &album,
            "-metadata",
            "title=Song",
            "-metadata",
            "track=1",
        ];
        ffmpeg(&args, &folder.join("01 - Song.flac")).await;
    }
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "twins", "music", path])
        .await;
    service
        .json(&["library", "scan", "twins", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "twins", "--limit", "10"])
        .await;
    // Alpha and Beta become two spellings with one record. Gamma and Delta
    // share a record too, but not a name.
    for (from, to, record) in [
        ("Alpha", "Dr. Phunk", 1),
        ("Beta", "Dr Phunk", 1),
        ("Gamma", "Gamma", 2),
        ("Delta", "Delta", 2),
    ] {
        sqlx::query(
            "WITH named AS (UPDATE entities SET title=$2 WHERE kind='artist' AND title=$1 RETURNING id)
             INSERT INTO entity_metadata(entity_id,kind,match_state,provider_entity_key)
             SELECT id,'artist','ready',$3::uuid FROM named
             ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
                 provider_entity_key=excluded.provider_entity_key",
        )
        .bind(from)
        .bind(to)
        .bind(format!("00000000-0000-0000-0000-00000000000{record}"))
        .execute(&db)
        .await
        .unwrap();
    }
    // Albums of their own join only when more than the name ties them to the
    // record, as a credit of the provider does.
    sqlx::query(
        "INSERT INTO music_contributors
             (entity_id,source,ordinal,role,label,name,artist_id,musicbrainz_key)
         SELECT t.id,'provider',0,'performer','artist',r.title,r.id,m.provider_entity_key
         FROM entities r JOIN entity_metadata m ON m.entity_id=r.id
         JOIN entities a ON a.parent_id=r.id JOIN entities t ON t.parent_id=a.id
         WHERE r.kind='artist'",
    )
    .execute(&db)
    .await
    .unwrap();
    service.setting("HEYA_METADATA_URL", "http://127.0.0.1:1");
    service.setting("HEYA_METADATA_TOKEN", "join-fixture");
    let _running = service.start("worker").await;
    let artists = async || -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT count(a.id) FROM entities r LEFT JOIN entities a ON a.parent_id=r.id
             WHERE r.kind='artist' GROUP BY r.id ORDER BY 1",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    for _ in 0..200 {
        if artists().await.len() == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(artists().await, [1, 1, 2]);
}
