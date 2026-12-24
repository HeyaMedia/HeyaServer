//! What the server tells an administrator about the files of a title.

use std::fs;

use uuid::Uuid;

use crate::{
    play_tracks::ffmpeg,
    support::{Api, Postgres, Service},
};

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn a_show_is_read_by_season_and_a_season_by_episode() {
    let pg = Postgres::with_storage("512m").await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let season = scratch
        .path()
        .join("Night Harbour (2020)")
        .join("Season 01");
    fs::create_dir_all(&season).unwrap();
    for number in [1, 2] {
        let args = [
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine",
            "-t",
            "1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "title=Commentary",
        ];
        ffmpeg(
            &args,
            &season.join(format!("Night Harbour (2020) - S01E0{number}.mkv")),
        )
        .await;
    }
    let root = scratch.path().to_str().unwrap();
    service.json(&["library", "add", "shows", "tv", root]).await;
    service
        .json(&["library", "scan", "shows", "--probe-limit", "0"])
        .await;
    service
        .json(&["library", "probe", "shows", "--limit", "10"])
        .await;
    let admin = service.create_account("boss", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &admin).await;
    let series: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='series'")
        .fetch_one(&db)
        .await
        .unwrap();
    let show = api.get(&format!("/v1/admin/metadata/{series}/files")).await;
    assert_eq!(show["seasons"][0]["episodes_with_file"], 2);
    assert_eq!(show["files"].as_array().unwrap().len(), 0);
    let season = show["seasons"][0]["id"].as_str().unwrap();
    let episodes = api.get(&format!("/v1/admin/metadata/{season}/files")).await;
    assert_eq!(episodes["total"], 2);
    let file = &episodes["episodes"][1]["files"][0];
    assert_eq!(file["name"], "Night Harbour (2020) - S01E02.mkv");
    assert_eq!(file["folder"], "Night Harbour (2020)/Season 01");
    assert_eq!(file["state"], "ok");
    assert_eq!(file["video"]["frame_rate"], 25.0);
    assert_eq!(file["video"]["bit_depth"], 8);
    assert_eq!(file["audio"][0]["commentary"], true);
    let one = episodes["episodes"][0]["id"].as_str().unwrap();
    let one = api.get(&format!("/v1/admin/metadata/{one}/files")).await;
    assert_eq!(one["total"], 1);
}
