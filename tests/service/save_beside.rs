use std::{collections::BTreeMap, fs, path::Path};

use serde_json::Value;
use sqlx::PgPool;

use super::support::{Api, Postgres, Service, eventually};

/// The action for each file, by its path.
fn actions(plan: &Value) -> BTreeMap<String, String> {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    plan["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|file| file["kind"] == "nfo")
        .map(|file| (text(&file["path"]), text(&file["action"])))
        .collect()
}

/// The IDs that the scan read from an NFO.
async fn read(db: &PgPool, path: &str) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT d.key,d.value FROM library_files_details d JOIN library_files f ON f.id=d.file_id
         WHERE f.path=$1 AND f.status<>'missing' AND d.key IN ('nfo_imdb','nfo_tmdb') ORDER BY d.key",
    )
    .bind(path)
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn details_beside_a_film_are_written_and_never_confirm_themselves() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("save_beside").await;
    let mut service = Service::new(url);
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    service.setting("HEYA_DATA_DIR", base.join("data").to_str().unwrap());
    let root = base.join("films");
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "Quiet Hill (2021)/Quiet Hill (2021).mkv",
        "not a real video",
    );
    write("Red Lake (2022)/Red Lake (2022).mkv", "not a real video");
    let theirs =
        "<movie>\n  <title>Red Lake</title>\n  <tmdbid>22</tmdbid>\n  <own>stays</own>\n</movie>\n";
    write("Red Lake (2022)/movie.nfo", theirs);
    service.cli(&["migrate"]).await;
    let folder = root.to_str().unwrap();
    service
        .json(&["library", "add", "films", "movies", folder])
        .await;
    let scan = async || {
        service
            .json(&["library", "scan", "films", "--probe-limit", "0"])
            .await;
        service
            .json(&["library", "probe", "films", "--limit", "10"])
            .await;
    };
    scan().await;
    sqlx::raw_sql(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
             SELECT id,'ready',gen_random_uuid() FROM entities WHERE kind='movie'
             ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
                 provider_entity_key=excluded.provider_entity_key;
         INSERT INTO entities_details(entity_id,key,value)
             SELECT id,'imdb','tt00000'||year FROM entities WHERE kind='movie'
             UNION ALL SELECT id,'tagline','Loud' FROM entities WHERE kind='movie'",
    )
    .execute(&db)
    .await
    .unwrap();
    let id = async |title: &str| -> String {
        sqlx::query_scalar("SELECT id::text FROM entities WHERE kind='movie' AND title=$1")
            .bind(title)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let (quiet, red) = (id("Quiet Hill").await, id("Red Lake").await);
    let plan = async |item: &str, write: bool| {
        let mut asked = vec!["library", "save-beside", "films", item];
        if write {
            asked.push("--write");
        }
        actions(&service.json(&asked).await)
    };
    let one = |path: &str, action: &str| BTreeMap::from([(path.to_owned(), action.to_owned())]);
    let own = "Quiet Hill (2021)/Quiet Hill (2021).nfo";
    let shared = "Red Lake (2022)/movie.nfo";

    // A dry run writes nothing.
    assert_eq!(plan(&quiet, false).await, one(own, "create"));
    assert_eq!(plan(&red, false).await, one(shared, "add"));
    assert!(!root.join(own).exists());
    assert_eq!(fs::read_to_string(root.join(shared)).unwrap(), theirs);

    plan(&quiet, true).await;
    plan(&red, true).await;
    let text = |path: &str| fs::read_to_string(root.join(Path::new(path))).unwrap();
    assert!(text(own).contains("tt000002021"), "{}", text(own));
    let added = text(shared);
    assert!(added.contains("<own>stays</own>") && added.contains("tt000002022"));
    let copies: Vec<_> = fs::read_dir(base.join("data/replaced"))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(copies, [theirs]);

    // The next scan sees both files, but only what the other program wrote.
    scan().await;
    assert!(read(&db, own).await.is_empty());
    let tmdb = vec![("nfo_tmdb".to_owned(), "22".to_owned())];
    assert_eq!(read(&db, shared).await, tmdb);
    let faulty: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM library_files WHERE class='sidecar' AND status NOT IN ('ok','missing')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(faulty, 0);
    assert_eq!(plan(&quiet, false).await, one(own, "nothing"));
    assert_eq!(plan(&red, false).await, one(shared, "nothing"));

    // A file that somebody changed is theirs, and a wrong one is left alone.
    write(own, "<movie><title>Mine</title><tmdbid>21</tmdbid></movie>");
    scan().await;
    assert_eq!(plan(&quiet, true).await, one(own, "add"));
    assert!(text(own).contains("<title>Mine</title>"));
    let other = "<movie><title>Other</title><imdbid>tt9999999</imdbid></movie>";
    write(shared, other);
    assert_eq!(plan(&red, true).await, one(shared, "leave"));
    // The scan reads the other ID, so the film is matched anew and nothing is
    // saved until then.
    scan().await;
    assert_eq!(plan(&red, true).await, BTreeMap::new());
    assert_eq!(text(shared), other);
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_library_that_asks_for_it_is_saved_beside_and_files_follow_their_video() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("save_queue").await;
    let mut service = Service::new(url);
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    service.setting("HEYA_DATA_DIR", base.join("data").to_str().unwrap());
    let root = base.join("films");
    let folder = root.join("Quiet Hill (2021)");
    fs::create_dir_all(&folder).unwrap();
    let old = folder.join("Quiet Hill (2021).mkv");
    fs::write(&old, "not a real video").unwrap();
    service.cli(&["migrate"]).await;
    service
        .json(&["library", "add", "films", "movies", root.to_str().unwrap()])
        .await;
    let scan = async || {
        service
            .json(&["library", "scan", "films", "--probe-limit", "0"])
            .await;
    };
    let ready = async || {
        sqlx::raw_sql(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
             SELECT id,'ready',gen_random_uuid() FROM entities WHERE kind='movie'
             ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
                 provider_entity_key=excluded.provider_entity_key",
        )
        .execute(&db)
        .await
        .unwrap();
    };
    scan().await;
    ready().await;
    let first = folder.join("Quiet Hill (2021).nfo");
    let looked = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM saved_titles")
            .fetch_one(&db)
            .await
            .unwrap()
    };

    // Both settings are off, so nothing is even queued.
    let worker = service.start("worker").await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    worker.stop().await;
    assert_eq!(looked().await, 0);
    assert!(!first.exists());

    sqlx::query(
        "INSERT INTO libraries_config(library_id,key,value) SELECT id,'save_nfo','true' FROM libraries",
    )
    .execute(&db)
    .await
    .unwrap();
    let worker = service.start("worker").await;
    eventually("the film is saved", async || {
        (looked().await == 1).then_some(())
    })
    .await;
    worker.stop().await;
    assert!(fs::read_to_string(&first).unwrap().contains("Quiet Hill"));

    // Another program puts its own file there, and writes it anew each day.
    let theirs = "<movie>\n  <title>Quiet Hill</title>\n  <own>stays</own>\n</movie>\n";
    let again = theirs.replace("stays", "is newer");
    fs::remove_file(&first).unwrap();
    for text in [theirs, again.as_str()] {
        fs::write(&first, text).unwrap();
        scan().await;
        ready().await;
        sqlx::query("UPDATE saved_titles SET looked_at=now()-interval '2 days'")
            .execute(&db)
            .await
            .unwrap();
        if text == theirs {
            // Only the second time is there an addition that can be lost.
            sqlx::query("DELETE FROM saved_titles")
                .execute(&db)
                .await
                .unwrap();
        } else {
            // Nothing else is new about the film.
            sqlx::query("UPDATE entities SET changed_at=now()-interval '9 days'")
                .execute(&db)
                .await
                .unwrap();
        }
        let worker = service.start("worker").await;
        eventually("the lost lines are back", async || {
            let now = fs::read_to_string(&first).unwrap();
            (now.len() > text.len() && now.contains("<year>2021</year>")).then_some(())
        })
        .await;
        worker.stop().await;
        let now = fs::read_to_string(&first).unwrap();
        assert!(
            now.contains(if text == theirs { "stays" } else { "is newer" }),
            "{now}"
        );
    }
    fs::remove_file(&first).unwrap();
    sqlx::query("DELETE FROM saved_files")
        .execute(&db)
        .await
        .unwrap();
    scan().await;
    sqlx::query("DELETE FROM saved_titles")
        .execute(&db)
        .await
        .unwrap();
    let worker = service.start("worker").await;
    eventually("the film has our file again", async || {
        (looked().await == 1 && first.exists()).then_some(())
    })
    .await;
    worker.stop().await;

    // Another program gives the video a new name.
    fs::rename(&old, folder.join("Quiet Hill (2021) [1080p].mkv")).unwrap();
    scan().await;
    let videos: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM library_files WHERE class='primary' AND status<>'missing'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(videos, ["Quiet Hill (2021)/Quiet Hill (2021) [1080p].mkv"]);
    ready().await;
    sqlx::query("DELETE FROM saved_titles")
        .execute(&db)
        .await
        .unwrap();
    let worker = service.start("worker").await;
    eventually("the film is saved again", async || {
        (looked().await == 1).then_some(())
    })
    .await;
    worker.stop().await;
    assert!(folder.join("Quiet Hill (2021) [1080p].nfo").exists());
    assert!(!first.exists());
}

/// Every file below a folder, by its path from there.
fn below(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(folder)
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| path.is_file())
        .map(|path| {
            let name = path.strip_prefix(folder).unwrap().to_str().unwrap();
            (name.to_owned(), fs::read(&path).unwrap())
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn pictures_and_sheets_go_along_with_a_moved_video() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("save_moves").await;
    let mut service = Service::new(url);
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    let data = base.join("data");
    service.setting("HEYA_DATA_DIR", data.to_str().unwrap());
    let root = base.join("films");
    let old = root.join("Quiet Hill (2021)");
    fs::create_dir_all(&old).unwrap();
    let video = old.join("Quiet Hill (2021).mp4");
    super::video_made::drawn(
        "testsrc2=size=320x180:rate=24:d=12",
        &["-c:v", "libx264", "-pix_fmt", "yuv420p"],
        &video,
    )
    .await;
    service.cli(&["migrate"]).await;
    service
        .json(&["library", "add", "films", "movies", root.to_str().unwrap()])
        .await;
    service.cli(&["library", "scan", "films"]).await;
    let (film, library): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("SELECT id,library_id FROM entities WHERE kind='movie'")
            .fetch_one(&db)
            .await
            .unwrap();
    let ready = async || {
        sqlx::raw_sql(
            "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
             SELECT id,'ready',gen_random_uuid() FROM entities WHERE kind='movie'
             ON CONFLICT (entity_id) DO UPDATE SET match_state='ready',
                 provider_entity_key=excluded.provider_entity_key",
        )
        .execute(&db)
        .await
        .unwrap();
    };
    ready().await;
    // A poster that a person chose.
    let hash = "0123456789abcdef0123456789abcdef";
    let uploads = data.join("uploads/artwork").join(film.to_string());
    fs::create_dir_all(&uploads).unwrap();
    image::RgbImage::from_pixel(20, 30, image::Rgb([200, 40, 40]))
        .save(uploads.join(format!("{hash}.webp")))
        .unwrap();
    sqlx::query("INSERT INTO entity_overrides(entity_id,key,value) VALUES($1,'artwork_poster',$2)")
        .bind(film)
        .bind(format!("upload:{film}/{hash}"))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO libraries_config(library_id,key,value)
         VALUES($1,'save_nfo','true'),($1,'save_pictures','true')",
    )
    .bind(library)
    .execute(&db)
    .await
    .unwrap();

    // The film is saved first and looked at again once its sheets are drawn.
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let admin = Api::login(&service, &server, &owner).await;
    let queue = format!("/v1/admin/libraries/{library}/previews");
    admin
        .request(reqwest::Method::POST, &queue, None, 202)
        .await;
    let worker = service.start("worker").await;
    eventually("the sheets are drawn", async || {
        let made: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM video_made WHERE kind='trickplay' AND outcome='made')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        made.then_some(())
    })
    .await;
    worker.stop().await;
    // Not by the row in `saved_titles`: new sheets take it away again.
    let saved = async || -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM river_job WHERE kind='save_beside' AND state='completed')",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let save = async || {
        sqlx::raw_sql("DELETE FROM saved_titles; DELETE FROM river_job")
            .execute(&db)
            .await
            .unwrap();
        let worker = service.start("worker").await;
        // The limit of the test, with the worker's own words when it runs out.
        if tokio::time::timeout(
            std::time::Duration::from_secs(58),
            eventually("the film is saved", async || saved().await.then_some(())),
        )
        .await
        .is_err()
        {
            let jobs: Vec<String> = sqlx::query_scalar("SELECT to_jsonb(j)::text FROM river_job j")
                .fetch_all(&db)
                .await
                .unwrap();
            panic!("the film was not saved: {jobs:#?}\n{}", worker.log());
        }
        worker.stop().await;
    };
    save().await;
    let first = below(&old);
    let names: Vec<&str> = first.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "Quiet Hill (2021).mp4",
            "Quiet Hill (2021).nfo",
            "Quiet Hill (2021).trickplay/320 - 10x10/0.jpg",
            "poster.webp",
        ]
    );

    // Another program takes the video alone, and a person changed nothing.
    // Heya's own sheets are gone, so the saved ones must have moved.
    let new = root.join("Quiet Hill (2021) [tmdb-1]");
    fs::create_dir_all(&new).unwrap();
    fs::rename(&video, new.join("Quiet Hill (2021) HD.mp4")).unwrap();
    fs::remove_dir_all(data.join("video")).unwrap();
    service.cli(&["library", "scan", "films"]).await;
    ready().await;
    save().await;
    let second = below(&new);
    let names: Vec<&str> = second.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "Quiet Hill (2021) HD.mp4",
            "Quiet Hill (2021) HD.nfo",
            "Quiet Hill (2021) HD.trickplay/320 - 10x10/0.jpg",
            "poster.webp",
        ]
    );
    let sheet = "trickplay/320 - 10x10/0.jpg";
    assert_eq!(
        second[&format!("Quiet Hill (2021) HD.{sheet}")],
        first[&format!("Quiet Hill (2021).{sheet}")]
    );
    assert_eq!(below(&old), BTreeMap::new());
    server.stop().await;
}
