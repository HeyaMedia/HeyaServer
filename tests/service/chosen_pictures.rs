//! Edit > Artwork of an artist: the pictures in its own folder stand in the
//! list, several backdrops can be chosen, and a choice wins on the page.
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{Api, Postgres, Service};

fn png(color: [u8; 4]) -> Vec<u8> {
    let picture = image::RgbaImage::from_pixel(64, 36, image::Rgba(color));
    let mut out = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn slot<'a>(answer: &'a Value, name: &str) -> &'a Value {
    let slots = answer["slots"].as_array().unwrap();
    slots.iter().find(|slot| slot["slot"] == name).unwrap()
}

/// The names of the listed files of this slot with their IDs.
fn files(answer: &Value, name: &str) -> Vec<(String, String)> {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let mut found: Vec<_> = answer["pictures"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|picture| picture["slot"] == name && picture["source"] == "file")
        .map(|picture| (text(&picture["file"]), text(&picture["id"])))
        .collect();
    found.sort();
    found
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn an_artist_shows_the_pictures_that_somebody_chose() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let data = tempfile::tempdir().unwrap();
    let home = data.path().join("Music/Paper Lanterns");
    let album = home.join("Low Tide");
    std::fs::create_dir_all(&album).unwrap();
    for (name, color) in [
        ("fanart.png", [200, 0, 0, 255]),
        ("backdrop1.png", [0, 200, 0, 255]),
        ("backdrop2.png", [0, 0, 200, 255]),
        ("logo.png", [255, 255, 255, 90]),
        ("cutout.png", [90, 0, 90, 200]),
        ("clearart.png", [0, 90, 90, 200]),
        ("banner.png", [90, 90, 0, 255]),
        ("landscape.png", [9, 90, 200, 255]),
    ] {
        std::fs::write(home.join(name), png(color)).unwrap();
    }
    let mut command = tokio::process::Command::new("ffmpeg");
    command.args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=440:d=1"]);
    for tag in [
        "artist=Paper Lanterns",
        "album_artist=Paper Lanterns",
        "album=Low Tide",
        "title=Harbour Lights",
        "track=1",
    ] {
        command.args(["-metadata", tag]);
    }
    let song = album.join("01 Harbour Lights.mp3");
    assert!(command.arg(song).status().await.unwrap().success());
    let mut service = Service::new(url);
    service.setting("HEYA_OFFLINE", "true");
    service.setting("HEYA_DATA_DIR", data.path().join("data").to_str().unwrap());
    service.cli(&["migrate"]).await;
    let root = data.path().join("Music");
    let root = root.to_str().unwrap();
    service
        .cli(&["library", "add", "Songs", "music", root])
        .await;
    service.cli(&["library", "scan", "Songs"]).await;
    let owner = service.create_account("owner", true).await;
    service.cli(&["user", "grant", "owner", "Songs"]).await;
    let artist: Uuid = sqlx::query_scalar("SELECT id FROM entities WHERE kind='artist'")
        .fetch_one(&db)
        .await
        .unwrap();
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &owner).await;
    let list = format!("/v1/admin/metadata/{artist}/artwork");
    let page = format!("/v1/items/{artist}/backdrops");
    let count = |answer: &Value| answer["pictures"].as_array().unwrap().len();

    // The tab counts what the page shows.
    let seen = api.get(&list).await;
    let all = files(&seen, "backdrop");
    assert_eq!(all.len(), 3, "{seen}");
    assert_eq!(slot(&seen, "backdrop")["total"], 3);
    assert_eq!(slot(&seen, "logo")["total"], 1);
    let item = api.get(&format!("/v1/items/{artist}")).await;
    for (kind, file) in [
        ("cutout", "cutout.png"),
        ("clearart", "clearart.png"),
        ("banner", "banner.png"),
        ("wide", "landscape.png"),
    ] {
        assert_eq!(slot(&seen, kind)["total"], 1, "{kind}");
        assert_eq!(files(&seen, kind)[0].0, file);
        let address = item["item"]["artwork"][kind].as_str().unwrap();
        assert!(!api.bytes(address, "private").await.is_empty(), "{kind}");
    }
    assert_eq!(count(&api.get(&page).await), 3);
    let shown = seen["pictures"][0]["preview"].as_str().unwrap();
    assert!(!api.bytes(shown, "private").await.is_empty());

    // Two of them, in this order.
    let choose = format!("{list}/backdrop");
    let two = json!([all[1].1, all[0].1]);
    let body = json!({"pictures": two});
    api.request(Method::PUT, &choose, Some(&body), 204).await;
    let seen = api.get(&list).await;
    assert_eq!(slot(&seen, "backdrop")["chosen"], two);
    assert_eq!(slot(&seen, "backdrop")["state"], "chosen");
    let first = api.get(&page).await;
    assert_eq!(count(&first), 2, "{first}");
    let main = api.get(&format!("/v1/items/{artist}")).await;
    let main = main["item"]["artwork"]["backdrop"]
        .as_str()
        .unwrap()
        .to_owned();
    api.bytes(&main, "private").await;

    // One that somebody uploads leads them.
    let send = async |path: &str, picture: Vec<u8>| {
        let request = reqwest::Client::new().post(api.url(path));
        let request = request.bearer_auth(api.session_token()).body(picture);
        assert_eq!(request.send().await.unwrap().status(), 204, "{path}");
    };
    let upload = format!("{choose}/upload");
    send(&upload, png([9, 9, 9, 255])).await;
    let seen = api.get(&list).await;
    assert_eq!(slot(&seen, "backdrop")["chosen"][0], "upload", "{seen}");
    assert_eq!(count(&api.get(&page).await), 3);
    let alone = json!({"pictures": ["upload"]});
    api.request(Method::PUT, &choose, Some(&alone), 204).await;
    assert_eq!(count(&api.get(&page).await), 4);
    for wrong in [
        json!({"pictures": []}),
        json!({"pictures": ["file:nothing"]}),
        json!({"pictures": [all[0].1, "upload"]}),
        json!({}),
    ] {
        api.request(Method::PUT, &choose, Some(&wrong), 400).await;
    }

    // Back to automatic takes the choice of several away too.
    api.request(Method::DELETE, &choose, None, 204).await;
    let seen = api.get(&list).await;
    assert_eq!(slot(&seen, "backdrop")["state"], "automatic");
    assert!(slot(&seen, "backdrop").get("chosen").is_none());
    assert_eq!(count(&api.get(&page).await), 3);

    // An uploaded picture goes before the file of the folder.
    let before = api.get(&format!("/v1/items/{artist}")).await;
    let before = before["item"]["artwork"]["cutout"].clone();
    let upload = format!("{list}/cutout/upload");
    send(&upload, png([255, 0, 0, 80])).await;
    let item = api.get(&format!("/v1/items/{artist}")).await;
    let cutout = item["item"]["artwork"]["cutout"].as_str().unwrap();
    assert_ne!(before, cutout);
    assert!(!api.bytes(cutout, "private").await.is_empty());
}
