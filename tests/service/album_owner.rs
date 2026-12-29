//! Songs without an album artist: the artist folder names the owner, together
//! with the tags.

use std::fs;
use std::path::Path;

use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service};

async fn song(folder: &Path, album: &str, track: u8, artist: &str) {
    fs::create_dir_all(folder).unwrap();
    let tags = [
        format!("title=Song {track}"),
        format!("artist={artist}"),
        format!("album={album}"),
        "date=2020".to_owned(),
        format!("track={track}"),
    ];
    let mut args = vec!["-f", "lavfi", "-i", "sine=440", "-t", "1"];
    for tag in &tags {
        args.extend(["-metadata", tag]);
    }
    let file = folder.join(format!("{track:02} - Song {track}.flac"));
    ffmpeg(&args, &file).await;
}

/// Each album with its artist and its songs.
async fn albums(db: &PgPool) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT a.title,p.title,count(t.id) FROM entities a
         JOIN entities p ON p.id=a.parent_id
         JOIN entities t ON t.parent_id=a.id AND t.available
         WHERE a.kind='album' AND a.available GROUP BY a.id,p.id ORDER BY 1,2",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

async fn read(service: &Service) {
    service
        .json(&["library", "scan", "songs", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "songs", "--limit", "50"])
        .await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_folder_and_its_tags_name_the_album_artist() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("Music");
    // Writers behind the name, and a song of a sister group.
    let mixed = root.join("North/First Light");
    song(&mixed, "First Light", 1, "North, A. Writer").await;
    song(&mixed, "First Light", 2, "North, B. Writer, C. Words").await;
    song(&mixed, "First Light", 3, "Sisters, B. Writer").await;
    // A shortened folder name: the tags know no artist "Salt".
    let short = root.join("Salt/Kitchen");
    song(&short, "Kitchen", 1, "Salt & Pepper").await;
    song(&short, "Kitchen", 2, "Salt & Pepper & Guest").await;
    // A compilation, where nothing says that the folder is an artist.
    let many = root.join("Sampler/Summer Hits");
    song(&many, "Summer Hits", 1, "One").await;
    song(&many, "Summer Hits", 2, "Two").await;
    // Two artists with one album title.
    song(&root.join("East/Home"), "Home", 1, "East").await;
    song(&root.join("West/Home"), "Home", 1, "West").await;
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "songs", "music", path])
        .await;
    read(&service).await;
    let row = |album: &str, artist: &str, songs| (album.to_owned(), artist.to_owned(), songs);
    let others = [
        row("Home", "East", 1),
        row("Home", "West", 1),
        row("Kitchen", "Salt & Pepper", 1),
        row("Kitchen", "Salt & Pepper & Guest", 1),
        row("Summer Hits", "One", 1),
        row("Summer Hits", "Two", 1),
    ];
    // No song is by "North" alone yet, so nothing proves the folder.
    let mut expected = vec![
        row("First Light", "North, A. Writer", 1),
        row("First Light", "North, B. Writer, C. Words", 1),
        row("First Light", "Sisters, B. Writer", 1),
    ];
    expected.extend(others.clone());
    assert_eq!(albums(&db).await, expected);

    // Plays, ratings and lists hang on the IDs of the songs.
    let songs = "SELECT array_agg(e.id ORDER BY f.path) FROM library_files f
         JOIN entity_files x ON x.file_id=f.id JOIN entities e ON e.id=x.entity_id
         WHERE f.path LIKE 'North/First Light/%'";
    let before: Vec<uuid::Uuid> = sqlx::query_scalar(songs).fetch_one(&db).await.unwrap();
    assert_eq!(before.len(), 3);

    // Another album proves it. The first one becomes whole, with its songs.
    let proof = root.join("North/Second Light");
    song(&proof, "Second Light", 1, "North").await;
    read(&service).await;
    let mut expected = vec![row("First Light", "North", 3)];
    expected.extend(others);
    expected.insert(5, row("Second Light", "North", 1));
    assert_eq!(albums(&db).await, expected);
    let after: Vec<uuid::Uuid> = sqlx::query_scalar(songs).fetch_one(&db).await.unwrap();
    assert_eq!(after, before);
    // The song of the sister group keeps its own credit.
    let credits: Vec<String> = sqlx::query_scalar(
        "SELECT a.title FROM item_credits c JOIN entities a ON c.credit_type='artist' AND a.id=c.artist_id
         WHERE c.entity_id=$1 ORDER BY 1",
    )
    .bind(after[2])
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(
        credits.contains(&"Sisters, B. Writer".to_owned()),
        "{credits:?}"
    );

    let listed = service.cli(&["library", "album-artists"]).await;
    assert!(
        listed.contains("1 albums belong to their folder, 0 change"),
        "{listed}"
    );
}
