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
    let pg = Postgres::start().await;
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

    // The same, for a program that takes the whole library page by page.
    let library: Uuid = sqlx::query_scalar("SELECT id FROM libraries")
        .fetch_one(&db)
        .await
        .unwrap();
    let whole = format!("/v1/admin/inventory?library_id={library}&limit=1");
    let first = api.get(&whole).await;
    let next = first["next"].as_str().unwrap();
    let second = api.get(&format!("{whole}&after={next}")).await;
    let mut paths = Vec::new();
    for page in [&first, &second] {
        let file = &page["files"][0];
        assert_eq!((&file["read"], &file["height"]), (&true.into(), &64.into()));
        let item = &file["items"][0];
        assert_eq!(
            (&item["kind"], &item["season"]),
            (&"series".into(), &1.into())
        );
        assert_eq!(item["title_id"], series.to_string());
        let ending = format!("E0{}.mkv", item["number"]);
        assert!(file["path"].as_str().unwrap().ends_with(&ending));
        paths.push(file["path"].clone());
    }
    assert_ne!(paths[0], paths[1]);
    let last = second["next"].as_str().unwrap();
    let end = api.get(&format!("{whole}&after={last}")).await;
    assert_eq!(end, serde_json::json!({"files": [], "next": null}));
}
