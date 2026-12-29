use std::fs;
use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use super::support::{Api, Postgres, Service, command_output, stdout};

/// One episode: English and Japanese audio, the English marked, and English
/// subtitles for the whole of it and for its signs alone.
async fn episode(scratch: &Path, file: &Path, size: &str) {
    let text = scratch.join("cue.srt");
    fs::write(&text, "1\n00:00:00,000 --> 00:00:02,000\nCue\n").unwrap();
    let picture = format!("testsrc2=size={size}:rate=24:duration=4");
    let text = text.to_str().unwrap();
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", &picture])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=4"])
        .args(["-f", "lavfi", "-i", "sine=frequency=330:duration=4"])
        .args(["-i", text, "-i", text])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args(["-map", "3:s", "-map", "4:s"])
        .args(["-c:v", "libx264", "-c:a", "aac", "-c:s", "srt"])
        .args(["-metadata:s:a:0", "language=eng"])
        .args(["-metadata:s:a:1", "language=jpn"])
        .args(["-metadata:s:s:0", "language=eng"])
        .args(["-metadata:s:s:1", "language=eng"])
        .args(["-metadata:s:s:1", "title=Signs & Songs"])
        .args(["-disposition:a:0", "default", "-disposition:a:1", "0"])
        .args(["-disposition:s:0", "default", "-disposition:s:1", "forced"])
        .arg(file);
    stdout(
        command_output(command, Duration::from_secs(30)).await,
        "generate episode",
        true,
    );
}

fn taken<'a>(answer: &'a Value, field: &str) -> Option<&'a Value> {
    let rows = answer[field].as_array().unwrap();
    rows.iter().find(|row| row["selected"] == true)
}

/// The language of the audio, whether the subtitle is the signs, and how wide
/// the version is, as the page and a start answer them.
fn choice(answer: &Value, width: &dyn Fn(&Value) -> u64) -> (String, Option<bool>, u64) {
    (
        taken(answer, "audio_tracks").unwrap()["language"]
            .as_str()
            .unwrap()
            .to_owned(),
        taken(answer, "subtitle_tracks").map(|track| track["forced"] == true),
        width(answer),
    )
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn a_choice_follows_the_show_by_every_way_in() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let large = scratch.path().join("large.mkv");
    let small = scratch.path().join("small.mkv");
    episode(scratch.path(), &large, "640x480").await;
    episode(scratch.path(), &small, "320x240").await;
    for show in ["Aoi (2020)", "Beni (2021)"] {
        let season = folder.path().join(show).join("Season 01");
        fs::create_dir_all(&season).unwrap();
        for number in 1..=2 {
            let name = format!("{show} - S01E{number:02}");
            fs::copy(&large, season.join(format!("{name} - 480p.mkv"))).unwrap();
            fs::copy(&small, season.join(format!("{name} - 240p.mkv"))).unwrap();
        }
    }
    let root = folder.path().to_str().unwrap();
    service.cli(&["library", "add", "tv", "tv", root]).await;
    service.cli(&["library", "scan", "tv"]).await;
    let episodes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM entity_specs e JOIN entities i ON e.kind='episode' AND i.id=e.id
         JOIN entities season ON season.id=i.parent_id
         JOIN entities show ON show.id=season.parent_id
         ORDER BY show.display_title,e.episode_number",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let [first, next, other, _] = episodes[..] else {
        panic!("{episodes:?}")
    };
    sqlx::query("INSERT INTO config(key,value) VALUES ('jellyfin_api','true')")
        .execute(&db)
        .await
        .unwrap();
    let account = service.account("viewer", "tv").await;
    let running = service.start("serve").await;
    let api = Api::login(&service, &running, &account).await;
    let page = |item| format!("/v1/items/{item}/tracks");
    let shown = |answer: &Value| {
        let file = &answer["file_id"];
        let versions = answer["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 2, "{answer}");
        let version = versions.iter().find(|v| &v["file_id"] == file).unwrap();
        version["width"].as_u64().unwrap()
    };
    let usual = ("eng".to_owned(), None, 640);
    let chosen = ("jpn".to_owned(), Some(true), 320);

    let before = api.get(&page(first)).await;
    assert_eq!(choice(&before, &shown), usual, "{before}");
    let id_of = |field: &str, pick: &dyn Fn(&Value) -> bool| {
        let rows = before[field].as_array().unwrap();
        rows.iter().find(|row| pick(row)).unwrap()["id"].clone()
    };
    let low = before["versions"].as_array().unwrap();
    let low = low.iter().find(|v| v["width"] == 320).unwrap()["file_id"].clone();
    let said = json!({
        "file_id": low,
        "audio_track": id_of("audio_tracks", &|row| row["language"] == "jpn"),
        "subtitle_track": id_of("subtitle_tracks", &|row| row["forced"] == true),
    });
    api.request(Method::PUT, &page(first), Some(&said), 200)
        .await;

    // The page of the next episode, and of another show.
    for (item, expected) in [(first, &chosen), (next, &chosen), (other, &usual)] {
        let answer = api.get(&page(item)).await;
        assert_eq!(&choice(&answer, &shown), expected, "{answer}");
    }

    // A start by Heya's players: the browser, the native one, and one that has
    // to have the picture converted.
    let low_next = api.get(&page(next)).await["file_id"].clone();
    for (profile, converts) in [
        (json!({"preset":"portable","hdr":false}), None),
        (json!({"preset":"native","hdr":false}), Some(false)),
        (
            json!({"preset":"portable","hdr":false,"max_height":144,"hls":true}),
            Some(true),
        ),
    ] {
        let body = json!({"item":next,"intent":"start","profile":profile});
        let play = api
            .request(Method::POST, "/v1/play", Some(&body), 201)
            .await;
        assert_eq!(
            choice(&play, &|_| 0),
            ("jpn".to_owned(), Some(true), 0),
            "{play}"
        );
        assert_eq!(play["file_id"], low_next, "{play}");
        if let Some(converts) = converts {
            let action = &play["playback"]["plan"]["action"];
            assert_eq!(action == "transcode", converts, "{play}");
        }
    }

    // An app of the Jellyfin kind takes the first version and its marked tracks.
    let device = "MediaBrowser Client=\"Test\", Device=\"Test\", DeviceId=\"1\", Version=\"1\"";
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let signed: Value = client
        .post(running.url("/Users/AuthenticateByName"))
        .header("Authorization", device)
        .json(&json!({"Username":account["username"],"Pw":account["password"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = signed["AccessToken"].as_str().expect("app sign-in");
    for (item, language, forced, width) in
        [(next, "jpn", Some(true), 320), (other, "eng", None, 640)]
    {
        let path = format!("/Items/{}/PlaybackInfo", item.simple());
        let answer = client
            .post(running.url(&path))
            .header("X-Emby-Token", token)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status().as_u16(), 200, "{path}");
        let info: Value = answer.json().await.unwrap();
        let source = &info["MediaSources"][0];
        let stream = |index: &Value| {
            let streams = source["MediaStreams"].as_array().unwrap();
            streams.iter().find(|s| &s["Index"] == index).unwrap()
        };
        let audio = stream(&source["DefaultAudioStreamIndex"]);
        assert_eq!(audio["Language"], language, "{info}");
        let subtitle = &source["DefaultSubtitleStreamIndex"];
        let signs = (!subtitle.is_null()).then(|| stream(subtitle)["IsForced"] == true);
        assert_eq!(signs, forced, "{info}");
        let picture = source["MediaStreams"].as_array().unwrap();
        let picture = picture.iter().find(|s| s["Type"] == "Video").unwrap();
        assert_eq!(picture["Width"], width, "{info}");
    }
    // Infuse plays only what it may download, and looks for a plug-in that Heya
    // does not have. The page of the browser client would be a broken answer.
    assert_eq!(signed["User"]["Policy"]["EnableContentDownloading"], true);
    let ask = async |path: String| {
        let request = client.get(running.url(&path)).header("X-Emby-Token", token);
        request
            .header("User-Agent", "Infuse/8")
            .send()
            .await
            .unwrap()
    };
    let title: Value = ask(format!("/Items/{}", next.simple()))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(title["CanDownload"], true, "{title}");
    assert_eq!(ask("/InfuseSync/Test".into()).await.status().as_u16(), 404);

    // The episode after a watched one is next. Once it is begun, it stands
    // among the begun ones, unless an app asks for it here too.
    let next_up = async |query: &str| {
        let page: Value = ask(format!("/Shows/NextUp{query}"))
            .await
            .json()
            .await
            .unwrap();
        let count = page["TotalRecordCount"].as_u64().unwrap();
        assert_eq!(
            count as usize,
            page["Items"].as_array().unwrap().len(),
            "{page}"
        );
        count
    };
    sqlx::query("UPDATE entities SET duration_ms=1400000 WHERE id=ANY($1)")
        .bind([first, next])
        .execute(&db)
        .await
        .unwrap();
    let account = Uuid::parse_str(signed["User"]["Id"].as_str().unwrap()).unwrap();
    for (item, position, finished) in [(first, 0_i64, true), (next, 600_000, false)] {
        sqlx::query(
            "INSERT INTO account_items(account_id,entity_id,position,position_unit,finished,
                 play_count,last_played_at,updated_at)
             VALUES($1,$2,$3,'ms',$4,1,now(),now())
             ON CONFLICT(account_id,entity_id) DO UPDATE SET position=excluded.position,
                 finished=excluded.finished,updated_at=excluded.updated_at",
        )
        .bind(account)
        .bind(item)
        .bind(position)
        .bind(finished)
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(next_up("?enableResumable=true").await, 1);
        for query in ["", "?enableResumable=false"] {
            assert_eq!(next_up(query).await, u64::from(finished), "{query}");
        }
    }
    running.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_title_arrives_with_its_file_and_a_season_has_a_number() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url);
    service.cli(&["migrate"]).await;
    let folder = tempfile::tempdir().unwrap();
    let season = folder.path().join("Aoi (2020)").join("Season 01");
    fs::create_dir_all(&season).unwrap();
    fs::write(season.join("Aoi (2020) - S01E01.mkv"), b"one").unwrap();
    let root = folder.path().to_str().unwrap();
    service.cli(&["library", "add", "tv", "tv", root]).await;
    service.cli(&["library", "scan", "tv"]).await;

    // Files and titles from before Heya kept the arrival get it with a scan.
    let known: i64 = sqlx::query_scalar(
        "WITH files AS (UPDATE library_files SET arrived_at=NULL RETURNING 1)
         , titles AS (UPDATE entities SET added_at=now()+interval '1 day' RETURNING 1)
         SELECT count(*) FROM titles",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(known, 3);
    service.cli(&["library", "scan", "tv"]).await;
    let (dated, late): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM library_files WHERE arrived_at<=now()),
                (SELECT count(*) FROM entities WHERE added_at>now())",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((dated, late), (1, 0));

    // Another program sets the change to the day of airing. That is no arrival,
    // and a title that was dated by it goes forward again. macOS moves the
    // birth of the file along with an older change, so the change is later there.
    let changed = if cfg!(target_os = "linux") {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)
    } else {
        std::time::SystemTime::now() + std::time::Duration::from_secs(3600)
    };
    fs::File::options()
        .write(true)
        .open(season.join("Aoi (2020) - S01E01.mkv"))
        .unwrap()
        .set_modified(changed)
        .unwrap();
    // A changed file is a replacement, whose title keeps its day. Only the next
    // scans see an unchanged file without an arrival.
    service.cli(&["library", "scan", "tv"]).await;
    sqlx::query("UPDATE entities SET added_at='1970-01-02'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE library_files SET arrived_at=NULL")
        .execute(&db)
        .await
        .unwrap();
    service.cli(&["library", "scan", "tv"]).await;
    service.cli(&["library", "scan", "tv"]).await;
    let old: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM entities WHERE added_at<now()-interval '1 day')
              + (SELECT count(*) FROM library_files WHERE arrived_at<now()-interval '1 day')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(old, 0);

    for (season, repeats) in [
        ("86 Eighty-Six (2021)", true),
        ("86 EIGHTY-SIX", true),
        ("86 Eighty-Six 2", false),
        ("Season 1", false),
    ] {
        let found: bool = sqlx::query_scalar("SELECT heya_season_repeats($1,'86 EIGHTY-SIX')")
            .bind(season)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(found, repeats, "{season}");
    }
}
