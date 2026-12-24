use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

use super::play_tracks::ffmpeg;
use super::support::{Postgres, Service, eventually};

const SCAN_LIMIT: Duration = Duration::from_secs(120);
const EXPECTED: [(&str, &str, [u64; 6]); 8] = [
    ("movies", "movies", [110, 30, 6, 2, 24, 1]),
    ("tv", "tv", [214, 79, 5, 4, 76, 2]),
    ("anime", "anime", [196, 107, 4, 3, 111, 1]),
    ("anime-absolute", "anime", [64, 58, 0, 0, 58, 0]),
    ("music", "music", [190, 100, 0, 6, 0, 2]),
    ("musicidv3", "music", [4, 4, 0, 0, 0, 0]),
    ("books", "books", [6, 6, 0, 0, 0, 0]),
    ("audiobooks", "audiobooks", [9, 9, 0, 0, 0, 0]),
];

fn path(value: &Path) -> &str {
    value.to_str().unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

async fn library(service: &Service, args: &[&str]) -> Value {
    let mut command = vec!["library"];
    command.extend(args);
    let output = service.cli_timeout(&command, true, SCAN_LIMIT).await;
    serde_json::from_str(&output).unwrap()
}

async fn rejected(service: &Service, args: &[&str]) {
    let mut command = vec!["library"];
    command.extend(args);
    service.cli_result(&command, false).await;
}

fn visit(folder: &Path, entries: &mut Vec<std::path::PathBuf>) {
    for child in fs::read_dir(folder).unwrap() {
        let child = child.unwrap();
        let kind = child.file_type().unwrap();
        if kind.is_dir() {
            visit(&child.path(), entries);
        } else {
            entries.push(child.path());
        }
    }
}

async fn snapshot(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws('|', id, xmin, path, content_stamp) FROM library_files ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

async fn count(db: &PgPool, query: &'static str) -> i64 {
    sqlx::query_scalar(query).fetch_one(db).await.unwrap()
}

async fn inspect_inventory(
    service: &Service,
    db: &PgPool,
    data: &Path,
) -> BTreeMap<&'static str, Vec<Value>> {
    let mut paths = Vec::new();
    visit(&data.join("library"), &mut paths);
    assert_eq!(paths.iter().filter(|p| p.is_file()).count(), 799);
    let links: Vec<_> = paths.iter().filter(|p| p.is_symlink()).collect();
    assert_eq!(links.len(), 379);
    assert!(
        links
            .iter()
            .all(|p| p.canonicalize().unwrap().starts_with(data))
    );
    let mut entries = BTreeMap::new();
    for (name, kind, [total, primary, extra, review, invalid, malformed]) in EXPECTED {
        let fixture = data.join("library").join(name);
        let target = data.join("media");
        let add = [
            "add",
            name,
            kind,
            path(&fixture),
            "--link-root",
            path(&target),
        ];
        assert_eq!(library(service, &add).await, library(service, &add).await);
        let result = library(service, &["scan", name]).await;
        for (field, value) in [
            ("added", total),
            ("files", total),
            ("needs_review", review),
            ("identified", primary - review),
            ("invalid_media", invalid),
            ("invalid_sidecars", malformed),
        ] {
            assert_eq!(result[field], value, "{name} {field}");
        }
        assert_eq!(result["classes"]["primary"], primary);
        assert_eq!(
            result["classes"]["extra"].as_u64().unwrap_or_default(),
            extra
        );
        let files = library(service, &["files", name]).await;
        let files = rows(&files);
        assert_eq!(
            files
                .iter()
                .map(|file| text(&file["path"]))
                .collect::<BTreeSet<_>>()
                .len() as u64,
            total
        );
        assert!(
            files
                .iter()
                .all(|file| !Path::new(text(&file["path"])).is_absolute())
        );
        assert_eq!(
            files
                .iter()
                .filter(|file| !file["last_error"].is_null()
                    && file["class"] == "primary"
                    && file["entry"].is_null())
                .count() as u64,
            review
        );
        let identified: Vec<_> = files
            .iter()
            .filter(|file| !file["entry"].is_null())
            .cloned()
            .collect();
        assert_eq!(identified.len() as u64, primary - review);
        assert!(identified.iter().all(|file| file["class"] == "primary"));
        entries.insert(name, identified);
        match name {
            "movies" => {
                assert!(
                    files
                        .iter()
                        .all(|file| !text(&file["path"]).contains("@eaDir"))
                );
                assert_eq!(result["classes"]["subtitle"], 2);
                assert_eq!(result["classes"]["index"], 1);
                assert!(
                    files
                        .iter()
                        .filter_map(|file| file["probe"]["streams"].as_array())
                        .flatten()
                        .any(|stream| stream["width"] == 3840)
                );
            }
            "music" => {
                assert_eq!(result["classes"]["lyrics"], 19);
                assert_eq!(result["classes"]["artwork"], 47);
                assert!(result["probes"].as_u64().unwrap() < primary);
            }
            "tv" => assert_eq!(result["classes"]["plexmatch"], 2),
            "musicidv3" => assert!(files.iter().all(|file| {
                text(&file["probe"]["format"]["duration"])
                    .parse::<f64>()
                    .unwrap()
                    > 119.0
            })),
            _ => {}
        }
    }
    let before = snapshot(db).await;
    for (name, _, [total, ..]) in EXPECTED {
        let repeat = library(service, &["scan", name]).await;
        assert_eq!(repeat["unchanged"], total);
        for key in ["probes", "added", "updated", "missing", "restored"] {
            assert_eq!(repeat[key], 0, "{name} {key}");
        }
    }
    assert_eq!(snapshot(db).await, before);
    assert_eq!(
        count(db, "SELECT count(DISTINCT file_id) FROM entity_files").await,
        378
    );
    for (name, kind, expected) in [
        ("movies", "movie", 27),
        ("tv", "series", 20),
        ("tv", "episode", 79),
        // 16 album artists and 4 track performers credited on someone else's album.
        ("music", "artist", 20),
        // One Apple release without a release group stays apart from the tagged pressing.
        ("music", "album", 23),
        ("musicidv3", "album", 2),
        ("anime", "series", 12),
        ("anime-absolute", "series", 9),
        ("books", "book", 6),
        ("audiobooks", "audiobook", 3),
    ] {
        let items = library(service, &["items", name]).await;
        let items = rows(&items);
        assert_eq!(
            items.iter().filter(|item| item["kind"] == kind).count(),
            expected,
            "{name} {kind}"
        );
        let ids: BTreeSet<_> = items.iter().map(|item| text(&item["id"])).collect();
        assert!(items.iter().all(|item| {
            item["parent_id"]
                .as_str()
                .is_none_or(|parent| ids.contains(parent))
        }));
    }
    // Lookups are on by default and wait for a worker. A scan fetches nothing itself.
    assert_eq!(
        count(
            db,
            "SELECT count(*) FROM entity_metadata
             WHERE provider_entity_key IS NOT NULL OR document_key IS NOT NULL"
        )
        .await,
        0
    );
    let stats = service.json(&["stats", "--json"]).await;
    assert_eq!(
        stats["library"],
        json!({"libraries":8,"files":793,"identified":378,"needs_review":15,"invalid_media":269,"invalid_sidecars":6})
    );
    assert!(!stats.to_string().contains(path(data)));
    entries
}

fn inspect_entries(entries: &BTreeMap<&str, Vec<Value>>) {
    let all = |name| {
        entries[name]
            .iter()
            .map(|file| &file["entry"])
            .collect::<Vec<_>>()
    };
    let one = |name, fragment| {
        let found: Vec<_> = entries[name]
            .iter()
            .filter(|file| text(&file["path"]).contains(fragment))
            .collect();
        assert_eq!(found.len(), 1, "{name} {fragment}");
        &found[0]["entry"]
    };
    let films = all("movies");
    assert_eq!(
        films
            .iter()
            .map(|e| (text(&e["title"]), e["year"].as_i64()))
            .collect::<BTreeSet<_>>()
            .len(),
        27
    );
    let mut parts: Vec<_> = films
        .iter()
        .filter(|e| text(&e["title"]).starts_with("Kill Bill"))
        .map(|e| e["part"].as_u64().unwrap())
        .collect();
    parts.sort_unstable();
    assert_eq!(parts, [1, 2]);
    let override_entry = one("movies", "Definitely Not This Movie");
    assert_eq!(override_entry["title"], "Definitely Not This Movie");
    assert_eq!(override_entry["year"], 2020);
    assert_eq!(override_entry["ids"], json!({"imdb":"tt9999999"}));
    assert_eq!(one("movies", "Alien (1979)")["ids"]["imdb"], "tt0078748");
    assert_eq!(
        one("movies", "Everything Everywhere")["ids"]["tmdb"],
        "545611"
    );
    let tv = all("tv");
    assert_eq!(
        tv.iter()
            .map(|e| (text(&e["title"]), e["year"].as_i64()))
            .collect::<BTreeSet<_>>()
            .len(),
        20
    );
    assert_eq!(
        tv.iter().map(|e| rows(&e["episodes"]).len()).sum::<usize>(),
        79
    );
    assert_eq!(one("tv", "Sherlock")["episodes"], json!([1, 2, 3]));
    assert_eq!(one("tv", "Slow.Horses.S01E03")["episodes"], json!([3, 4]));
    assert_eq!(one("tv", "The Christmas Invasion")["season"], 0);
    assert_eq!(
        tv.iter()
            .filter(|e| e["title"] == "Doctor Who")
            .map(|e| e["year"].as_u64().unwrap())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([1963, 2005])
    );
    assert_eq!(
        tv.iter()
            .filter(|e| e["title"] == "3 Body Problem")
            .map(|e| text(&e["ids"]["tvdb"]))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["421555"])
    );
    let anime = all("anime");
    assert_eq!(
        anime
            .iter()
            .map(|e| text(&e["title"]))
            .collect::<BTreeSet<_>>()
            .len(),
        12
    );
    let mut numbered: Vec<_> = anime
        .iter()
        .filter(|e| e["ids"]["tvdb"] == "371898")
        .map(|e| e["episodes"][0].as_u64().unwrap())
        .collect();
    numbered.sort_unstable();
    assert_eq!(numbered, (1..=23).collect::<Vec<_>>());
    assert!(
        all("anime-absolute")
            .iter()
            .all(|e| e["absolute"].as_u64().is_some_and(|n| n > 0) && e["season"].is_null())
    );
    assert_eq!(one("anime-absolute", "02v2")["ids"]["anidb"], "452");
    assert_eq!(one("anime-absolute", "Yamato 2 - 24")["absolute"], 24);
    let tracks = all("music");
    assert_eq!(
        tracks
            .iter()
            .map(|e| text(&e["creator"]))
            .collect::<BTreeSet<_>>()
            .len(),
        16
    );
    assert_eq!(
        tracks
            .iter()
            .map(|e| (
                text(&e["creator"]),
                e["ids"]["itunes_album"]
                    .as_str()
                    .unwrap_or_else(|| text(&e["album"])),
                e["year"].as_i64()
            ))
            .collect::<BTreeSet<_>>()
            .len(),
        22
    );
    assert_eq!(one("music", "Blue Calx")["disc"], 2);
    assert_eq!(one("music", "Lust for Life")["artist"], "Iggy Pop");
    assert!(one("music", "Horn in the Middle")["track"].is_null());
    assert_eq!(
        one("music", "freaks_out")["ids"]["itunes_artist"],
        "591024034"
    );
    assert_eq!(one("music", "Polyethylene")["disc"], 2);
    let tags = all("musicidv3");
    assert_eq!(
        tags.iter()
            .map(|e| text(&e["ids"]["musicbrainz_release_group"]))
            .collect::<BTreeSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        tags.iter()
            .map(|e| (
                text(&e["creator"]),
                text(&e["title"]),
                e["track"].as_u64().unwrap()
            ))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            ("ano", "ちゅ、多様性。", 1),
            ("ano", "Chu,Tayousei.", 1),
            ("Ado", "うっせぇわ", 1),
            ("Ado", "踊", 2)
        ])
    );
    assert_eq!(one("books", "Dune Messiah")["creator"], "Frank Herbert");
    let mut books = BTreeMap::new();
    for entry in all("audiobooks") {
        *books.entry(text(&entry["title"])).or_insert(0) += 1;
    }
    assert_eq!(
        books,
        BTreeMap::from([
            ("The Hobbit", 3),
            ("The Martian", 2),
            ("Project Hail Mary", 4)
        ])
    );
}

/// Reading a file again changes only when it was inspected.
fn without_probe_time(mut files: Value) -> Value {
    for file in files.as_array_mut().unwrap() {
        file.as_object_mut().unwrap().remove("probed_at");
    }
    files
}

async fn interrupted_scan(service: &Service, database: &str, workspace: &Path, root: &Path) {
    let tools = workspace.join("tools");
    fs::create_dir(&tools).unwrap();
    let program = tools.join("ffprobe");
    fs::write(&program, "#!/bin/sh\ntouch \"$GATE/started\"\nfor attempt in $(seq 1 400); do\n    [ ! -e \"$GATE/continue\" ] || break\n    sleep 0.05\ndone\n[ -e \"$GATE/continue\" ] || exit 1\nexec \"$REAL_PROBE\" \"$@\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let inherited = std::env::var_os("PATH").expect("PATH");
    let probe = std::env::split_paths(&inherited)
        .map(|p| p.join("ffprobe"))
        .find(|p| p.is_file())
        .expect("ffprobe on PATH");
    let search = std::env::join_paths(
        std::iter::once(tools.clone()).chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let mut paused = Service::new(database.to_owned());
    paused.setting("GATE", path(&tools));
    paused.setting("REAL_PROBE", path(&probe));
    paused.setting("PATH", search.to_str().unwrap());
    let args = ["library", "scan", "new", "--reprobe"];
    let observed = async || without_probe_time(library(service, &["files", "new"]).await);
    let before = observed().await;
    let scan = tokio::spawn(async move { paused.json(&args).await });
    eventually("probe started after inventory", async || {
        tools.join("started").exists().then_some(())
    })
    .await;
    service.failure(&args, "already scanning").await;
    let incoming = root.join("incoming.mkv");
    fs::write(&incoming, []).unwrap();
    fs::write(tools.join("continue"), []).unwrap();
    let output = scan.await.unwrap();
    assert_eq!(output["files"], rows(&before).len());
    fs::remove_file(incoming).unwrap();
    assert_eq!(observed().await, before);
    let mut no_probe = Service::new(database.to_owned());
    no_probe.setting("PATH", path(&workspace.join("absent")));
    no_probe.failure(&args, "ffprobe").await;
    // The work stays queued with the earlier results, and the next scan finishes it.
    let queued = observed().await;
    assert!(
        rows(&queued)
            .iter()
            .all(|f| f["inspection_pending"] == true)
    );
    assert_eq!(file_ids(&queued), file_ids(&before));
    library(service, &["scan", "new"]).await;
    assert_eq!(observed().await, before);
}

fn file_ids(files: &Value) -> BTreeMap<&str, &Value> {
    rows(files)
        .iter()
        .map(|row| (text(&row["path"]), &row["id"]))
        .collect()
}

async fn lifecycle(service: &Service, database: &str, db: &PgPool, workspace: &Path) {
    let root = workspace.join("films");
    let folder = root.join("One (2000)");
    fs::create_dir_all(&folder).unwrap();
    let first = folder.join("One (2000).mkv");
    let second = root.join("Two (2001).mp4");
    let source = workspace.join("synthetic.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180:d=1",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
        ],
        &source,
    )
    .await;
    fs::copy(&source, &first).unwrap();
    fs::write(&second, b"corrupt video data".repeat(10)).unwrap();
    symlink(&root, root.join("loop")).unwrap();
    fs::create_dir(root.join(".hidden")).unwrap();
    fs::write(root.join(".hidden/hidden.mkv"), []).unwrap();
    library(service, &["add", "new", "movies", path(&root)]).await;
    rejected(service, &["add", "new", "music", path(&root)]).await;
    rejected(service, &["scan", "nonexistent"]).await;
    let initial = library(service, &["scan", "new"]).await;
    assert_eq!(initial["added"], 2);
    assert_eq!(initial["invalid_media"], 1);
    assert_eq!(
        rows(&library(service, &["files", "new", "--review"]).await).len(),
        1
    );
    let original = library(service, &["files", "new"]).await;
    let nfo = folder.join("movie.nfo");
    fs::write(&nfo, "<movie><title>Correction</title><originaltitle>One</originaltitle><year>2000</year></movie>").unwrap();
    let result = library(service, &["scan", "new"]).await;
    assert_eq!(
        (&result["added"], &result["updated"], &result["probes"]),
        (&json!(1), &json!(1), &json!(0))
    );
    assert!(
        rows(&library(service, &["files", "new"]).await)
            .iter()
            .any(|row| row["entry"]["title"] == "Correction")
    );
    fs::write(&nfo, "<movie>").unwrap();
    let result = library(service, &["scan", "new"]).await;
    assert_eq!(result["invalid_sidecars"], 1);
    assert_eq!(result["updated"], 2);
    assert!(
        rows(&library(service, &["files", "new"]).await)
            .iter()
            .any(|row| row["entry"]["title"] == "One")
    );
    fs::remove_file(nfo).unwrap();
    // Keep the file itself: a different file at the same path gets a new ID.
    let parked = workspace.join("parked.mkv");
    fs::rename(&first, &parked).unwrap();
    // Gone files wait for an administrator before they count as missing.
    let result = library(service, &["scan", "new"]).await;
    assert_eq!(
        (&result["missing"], &result["missing_held"]),
        (&json!(0), &json!(2))
    );
    assert_eq!(rows(&library(service, &["files", "new"]).await).len(), 3);
    service.confirm_missing("new", 2).await;
    assert_eq!(rows(&library(service, &["files", "new"]).await).len(), 1);
    assert_eq!(
        rows(&library(service, &["files", "new", "--missing"]).await).len(),
        3
    );
    fs::rename(&parked, &first).unwrap();
    // Write in place. `fs::copy` would create a new file on macOS.
    fs::write(&second, fs::read(&source).unwrap()).unwrap();
    let scan = library(service, &["scan", "new"]).await;
    assert_eq!(scan["restored"], 1);
    assert_eq!(scan["updated"], 1);
    assert_eq!(scan["invalid_media"], 0);
    assert_eq!(
        file_ids(&original),
        file_ids(&library(service, &["files", "new"]).await)
    );
    assert_eq!(
        library(service, &["scan", "new", "--reprobe"]).await["probes"],
        2
    );
    interrupted_scan(service, database, workspace, &root).await;

    let before = library(service, &["files", "new"]).await;
    let link = root.join("escape.mp4");
    for target in [&source, &root.join("nonexistent")] {
        symlink(target, &link).unwrap();
        rejected(service, &["scan", "new"]).await;
        fs::remove_file(&link).unwrap();
    }
    let offline = workspace.join("offline");
    fs::rename(&root, &offline).unwrap();
    rejected(service, &["scan", "new"]).await;
    fs::create_dir(&root).unwrap();
    rejected(service, &["scan", "new"]).await;
    assert_eq!(library(service, &["files", "new"]).await, before);
    // Even an allowed empty folder marks nothing: an empty mount point looks
    // the same.
    let result = library(service, &["scan", "new", "--allow-empty"]).await;
    assert_eq!(
        (&result["missing"], &result["missing_held"]),
        (&json!(0), &json!(2))
    );
    fs::remove_dir(&root).unwrap();
    fs::rename(offline, &root).unwrap();
    assert_eq!(library(service, &["scan", "new"]).await["restored"], 0);
    let files = library(service, &["files", "new"]).await;
    assert_eq!(
        without_probe_time(files),
        without_probe_time(before.clone())
    );
    for i in 0..520 {
        fs::write(root.join(format!("Test {i:03} (2021).mkv")), []).unwrap();
    }
    sqlx::query(
        "ALTER TABLE library_files ADD CONSTRAINT late_failure CHECK(path <> 'Test 519 (2021).mkv')",
    )
    .execute(db)
    .await
    .unwrap();
    rejected(service, &["scan", "new"]).await;
    let files = library(service, &["files", "new"]).await;
    assert_eq!(
        without_probe_time(files),
        without_probe_time(before.clone())
    );
    sqlx::query("ALTER TABLE library_files DROP CONSTRAINT late_failure")
        .execute(db)
        .await
        .unwrap();
    let job = library(service, &["scan", "new", "--queue"]).await;
    assert_eq!(library(service, &["scan", "new", "--queue"]).await, job);
    let id = job["job_id"].as_i64().unwrap();
    let worker = service.start("worker").await;
    eventually("queued scan completed", async || {
        let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap();
        (state == "completed").then_some(())
    })
    .await;
    eventually("queued scan published 522 items", async || {
        (rows(&library(service, &["items", "new", "--limit", "1000"]).await).len() == 522)
            .then_some(())
    })
    .await;
    worker.stop().await;
    let all = ["files", "new", "--limit", "1000"];
    assert_eq!(rows(&library(service, &all).await).len(), 522);
    assert_eq!(library(service, &["scan", "new"]).await["unchanged"], 522);
}

async fn artist_rescan(service: &Service, db: &PgPool, workspace: &Path) {
    let root = workspace.join("artist-credit");
    let artist = root.join("Duo");
    let album = artist.join("2024 - First");
    fs::create_dir_all(&album).unwrap();
    fs::write(album.join("01 - Example.flac"), []).unwrap();
    let sidecar = artist.join("artist.nfo");
    fs::write(&sidecar, "<artist><name>Duo</name><musicbrainzartistid>11111111-1111-4111-8111-111111111111</musicbrainzartistid></artist>").unwrap();
    let library_id = library(service, &["add", "credit", "music", path(&root)]).await;
    service
        .cli(&["library", "configure", "credit", "--enrich", "true"])
        .await;
    let scan = ["scan", "credit", "--probe-limit", "0"];
    library(service, &scan).await;
    let artist: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM entities WHERE library_id=$1 AND kind='artist'")
            .bind(text(&library_id).parse::<uuid::Uuid>().unwrap())
            .fetch_one(db)
            .await
            .unwrap();
    let saved = sqlx::query("UPDATE entity_metadata SET match_state='ready',provider_entity_key=gen_random_uuid(),language='en-US',document_key='fixture-prior' WHERE entity_id=$1").bind(artist).execute(db).await.unwrap();
    assert_eq!(saved.rows_affected(), 1);
    sqlx::query("INSERT INTO entity_overrides(entity_id,key,value) VALUES($1,'title','Custom')")
        .bind(artist)
        .execute(db)
        .await
        .unwrap();
    library_reset(service, db, &sidecar, &scan, artist).await;
}

async fn library_reset(
    service: &Service,
    db: &PgPool,
    sidecar: &Path,
    scan: &[&str],
    artist: uuid::Uuid,
) {
    fs::remove_file(sidecar).unwrap();
    library(service, scan).await;
    let change: (String, bool, bool, String) = sqlx::query_as(
        "SELECT m.match_state,m.provider_entity_key IS NULL,m.document_key IS NULL,o.value
        FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
        JOIN entity_overrides o ON o.entity_id=e.id AND o.key='title'
        WHERE e.id=$1 AND e.available",
    )
    .bind(artist)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        change,
        ("queued".to_owned(), true, true, "Custom".to_owned())
    );
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and the bundled scanner fixtures"]
async fn library_inventory_and_scan_lifecycle() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let service = Service::new(url.clone());
    service.cli(&["migrate"]).await;
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .canonicalize()
        .unwrap();
    inspect_entries(&inspect_inventory(&service, &db, &data).await);
    let workspace = tempfile::tempdir().unwrap();
    lifecycle(&service, &url, &db, workspace.path()).await;
    artist_rescan(&service, &db, workspace.path()).await;
}
