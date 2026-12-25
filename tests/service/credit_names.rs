//! A tag entry that names several people gives each their own credit, in the
//! scan and in the command that runs over the saved credits.

use std::{fs, path::Path};

use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service};

const ANNA: &str = "3f2b9c64-5d1a-4f7e-9a21-8c0d6e5b4a10";
const BEN: &str = "9d7e1a52-0c3b-4b86-a4f9-2e6c8b1d7f35";
const DUO: &str = "c54d9d94-e94f-4d8d-850d-1c314bd4ee15";

async fn song(folder: &Path, track: u8, composer: &str) {
    fs::create_dir_all(folder).unwrap();
    let tags = [
        format!("title=Song {track}"),
        "artist=Folder Artist".to_owned(),
        "album=Shared".to_owned(),
        format!("track={track}"),
        format!("composer={composer}"),
    ];
    let mut args = vec!["-f", "lavfi", "-i", "sine=440", "-t", "1"];
    for tag in &tags {
        args.extend(["-metadata", tag]);
    }
    ffmpeg(&args, &folder.join(format!("{track:02}.flac"))).await;
}

async fn composers(db: &PgPool, title: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT c.name,c.musicbrainz_key::text FROM music_contributors c
         JOIN entities e ON e.id=c.entity_id
         WHERE e.title=$1 AND c.role='composer' ORDER BY c.ordinal",
    )
    .bind(title)
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn joined_names_are_split_by_the_scan_and_by_the_command() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let scratch = tempfile::tempdir().unwrap();
    let mut service = Service::new(url);
    service.setting("HOME", scratch.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let root = scratch.path().join("Music");
    let folder = root.join("Folder Artist/Shared (2020)");
    song(&folder, 1, "Anna Alpha").await;
    song(&folder, 2, "Ben Beta").await;
    let path = root.to_str().unwrap();
    service
        .json(&["library", "add", "credits", "music", path])
        .await;
    service
        .json(&["library", "scan", "credits", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "credits", "--limit", "10"])
        .await;
    for (name, id) in [("Anna Alpha", ANNA), ("Ben Beta", BEN)] {
        sqlx::query("UPDATE music_contributors SET musicbrainz_key=$2::uuid WHERE name=$1")
            .bind(name)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }

    song(&folder, 3, "Anna Alpha, Ben Beta, Anna Alpha").await;
    service.json(&["library", "scan", "credits"]).await;
    service
        .json(&["library", "probe", "credits", "--limit", "10"])
        .await;
    let expected = vec![
        ("Anna Alpha".to_owned(), Some(ANNA.to_owned())),
        ("Ben Beta".to_owned(), Some(BEN.to_owned())),
    ];
    assert_eq!(composers(&db, "Song 3").await, expected);

    // The same credit as it was saved before the scan knew the rule.
    sqlx::raw_sql(
        "DELETE FROM music_contributors c USING entities e
         WHERE e.id=c.entity_id AND e.title='Song 3' AND c.role='composer';
         INSERT INTO music_contributors(entity_id,source,ordinal,role,label,name)
         SELECT id,'local',9,'composer','composer','Anna Alpha, Ben Beta, Anna Alpha'
         FROM entities WHERE title='Song 3'",
    )
    .execute(&db)
    .await
    .unwrap();
    service.cli(&["library", "credit-names"]).await;
    assert_eq!(composers(&db, "Song 3").await.len(), 1);
    service.cli(&["library", "credit-names", "--apply"]).await;
    assert_eq!(composers(&db, "Song 3").await, expected);
    let kept = fs::read_dir(scratch.path().join(".cache/heya/import"))
        .unwrap()
        .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(kept.contains("Anna Alpha, Ben Beta, Anna Alpha"));

    // A duo of its own stays whole, and its ID on one of the two is not taken.
    sqlx::query(
        "INSERT INTO music_artist_names(name,mbid,title,checked_at)
         VALUES('anna alpha & ben beta',$1::uuid,'Anna Alpha & Ben Beta',now())",
    )
    .bind(DUO)
    .execute(&db)
    .await
    .unwrap();
    song(&folder, 4, "Anna Alpha & Ben Beta, Carl Gamma").await;
    song(&folder, 5, "Anna Alpha").await;
    service.json(&["library", "scan", "credits"]).await;
    service
        .json(&["library", "probe", "credits", "--limit", "10"])
        .await;
    assert_eq!(
        composers(&db, "Song 4").await,
        [("Anna Alpha & Ben Beta, Carl Gamma".to_owned(), None)]
    );
    sqlx::query(
        "UPDATE music_contributors SET musicbrainz_key=$1::uuid
         WHERE entity_id=(SELECT id FROM entities WHERE title='Song 5') AND role='composer'",
    )
    .bind(DUO)
    .execute(&db)
    .await
    .unwrap();
    service.cli(&["library", "credit-names", "--apply"]).await;
    assert_eq!(
        composers(&db, "Song 5").await,
        [("Anna Alpha".to_owned(), Some(ANNA.to_owned()))]
    );
    // A rescan of the changed file runs the rule over that song again.
    fs::remove_file(folder.join("05.flac")).unwrap();
    song(&folder, 5, "Anna Alpha;Ben Beta").await;
    service.json(&["library", "scan", "credits"]).await;
    service
        .json(&["library", "probe", "credits", "--limit", "10"])
        .await;
    let ids: Vec<Option<String>> = composers(&db, "Song 5")
        .await
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    assert_eq!(ids, [Some(ANNA.to_owned()), Some(BEN.to_owned())]);
}
