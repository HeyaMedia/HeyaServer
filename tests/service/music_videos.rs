use std::{fs, time::Duration};

use reqwest::Method;
use serde_json::json;
use tokio::process::Command;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, command_output, stdout};

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn local_music_videos_keep_their_identity_and_respect_both_grants() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let person = service.create_account("viewer", false).await;
    let folder = tempfile::tempdir().unwrap();
    let music = folder.path().join("songs");
    let clips = folder.path().join("clips");
    fs::create_dir(&music).unwrap();
    fs::create_dir_all(clips.join("Harbor")).unwrap();
    let path = clips.join("Harbor/Sparks (Live) [a1b2c3d4e5F].mkv");
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=320x240:r=10",
            "-f",
            "lavfi",
            "-i",
            "anullsrc",
            "-t",
            "5",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ])
        .arg(&path);
    stdout(
        command_output(ffmpeg, Duration::from_secs(30)).await,
        "make a silent sample",
        true,
    );
    for (name, kind, root) in [
        ("clips", "music_videos", &clips),
        ("songs", "music", &music),
    ] {
        service
            .cli(&["library", "add", name, kind, root.to_str().unwrap()])
            .await;
    }
    let artist: Uuid = sqlx::query_scalar(
        "INSERT INTO entities(library_id,entity_key,kind,title,sort_title,display_title,available)
         SELECT id,'harbor','artist','Harbor','harbor','Harbor',true FROM libraries
         WHERE kind='music' RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let scan = async || -> Uuid {
        service.cli(&["library", "scan", "clips"]).await;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT e.id FROM entities e JOIN entity_fields d ON d.entity_id=e.id
             WHERE e.kind='music_video' AND e.available AND e.parent_id IS NULL
               AND d.field_type='detail' AND d.key='youtube' AND d.value='a1b2c3d4e5F'",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(ids.len(), 1);
        ids[0]
    };
    let id = scan().await;
    assert_eq!(scan().await, id);
    service.cli(&["user", "grant", "viewer", "clips"]).await;
    let server = service.start("serve").await;
    let viewer = Api::login(&service, &server, &person).await;
    let browse = "/v1/browse?view=library&group=music_videos";
    let result = viewer.get(browse).await;
    let item = &result["items"][0];
    assert_eq!(item["id"], json!(id), "{result}");
    assert_eq!(item["kind"], "music_video");
    assert_eq!(item["title"], "Harbor – Sparks (Live)");
    assert_eq!(item["creator"], "Harbor");
    assert!(item["artist_id"].is_null());
    assert_eq!(item["playable"], true);
    let search = viewer
        .get("/v1/browse?view=search&group=music_videos&q=Sparks")
        .await;
    assert!(search.to_string().contains(&id.to_string()), "{search}");
    let play =
        json!({"item":id,"intent":"start", "profile":{"preset":"native","hdr":false,"hls":true}});
    viewer
        .request(Method::POST, "/v1/play", Some(&play), 201)
        .await;
    service.cli(&["user", "grant", "viewer", "songs"]).await;
    let videos = format!("/v1/music/artists/{artist}/videos");
    let page = viewer.get(&videos).await;
    assert_eq!(page["local"][0]["id"], json!(id), "{page}");
    assert_eq!(page["local"][0]["artist_id"], json!(artist));
    service.cli(&["user", "revoke", "viewer", "clips"]).await;
    assert_eq!(viewer.get(&videos).await["local"], json!([]));
}
