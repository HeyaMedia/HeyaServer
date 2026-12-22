use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use super::support::{Api, Postgres, Service, eventually};

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn storage_and_deferred_probes() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url.clone());
    service.cli(&["migrate"]).await;
    let data = tempfile::tempdir().unwrap();
    let movie = data.path().join("synthetic.mp4");
    let music = data.path().join("synthetic.mp3");
    generate(
        &movie,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=24",
            "-t",
            "2",
            "-c:v",
            "libx264",
        ],
    )
    .await;
    generate(
        &music,
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:a",
            "libmp3lame",
        ],
    )
    .await;
    removed_mounts(
        &service,
        &db,
        &data.path().join("TV/Foreign Series"),
        &movie,
    )
    .await;
    deferred_probes(&service, &db, &data.path().join("Deferred music"), &music).await;
    playback_probe_lock(
        &mut service,
        &db,
        &data.path().join("Playback lock"),
        &movie,
    )
    .await;
    let mut remote = Service::new(url);
    remote.setting("HEYA_LIBRARY_TEST_REMOTE", "1");
    network_reads(&remote, &db, &data.path().join("Network"), &movie).await;
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn smb_admin_storage_contract() {
    let pg = Postgres::start().await;
    let (url, _) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let media = tempfile::tempdir().unwrap();
    let root = media.path().canonicalize().unwrap();
    let replacement = root.join("replacement");
    fs::create_dir(&replacement).unwrap();
    service.setting("HEYA_LIBRARY_ROOTS", root.to_str().unwrap());
    let credentials = service.create_account("admin", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &credentials).await;
    let libraries = "/v1/admin/libraries";
    let invalid_smb =
        json!({"storage":"smb","path":"Films","host":"127.0.0.1","port":0,"share":""});
    api.request(
        Method::POST,
        libraries,
        Some(&json!({"name":"fixture","kind":"movies","paths":[invalid_smb]})),
        400,
    )
    .await;
    let created = api.request(Method::POST, libraries,
        Some(&json!({"name":"fixture","kind":"movies","paths":[{"storage":"local","path":root}]})), 201).await;
    let library = created["id"].as_str().unwrap();
    let paths = format!("{libraries}/{library}/paths");
    let rows = api.get(libraries).await;
    let first = &rows[0]["paths"][0];
    assert_eq!(first["storage"], "local");
    assert_eq!(first["path"], json!(root));
    assert!(!first["has_credentials"].as_bool().unwrap());
    let initial = format!("{paths}/{}", first["id"].as_str().unwrap());
    assert_eq!(
        api.request(Method::DELETE, &initial, None, 409).await["code"],
        "library_last_path"
    );
    let added = api
        .request(
            Method::POST,
            &paths,
            Some(&json!({"storage":"local","path":replacement})),
            201,
        )
        .await;
    let added = format!("{paths}/{}", added["id"].as_str().unwrap());
    assert_eq!(api.get(&added).await["path"], json!(replacement));
    api.request(Method::DELETE, &initial, None, 204).await;
    assert_eq!(api.get(&paths).await.as_array().unwrap().len(), 1);
    api.request(Method::DELETE, &format!("{libraries}/{library}"), None, 204)
        .await;
    server.stop().await;
}

async fn generate(path: &Path, args: &[&str]) {
    let output = timeout(
        Duration::from_secs(30),
        Command::new("ffmpeg")
            .kill_on_drop(true)
            .args(["-nostdin", "-v", "error"])
            .args(args)
            .arg(path)
            .output(),
    )
    .await
    .unwrap()
    .expect("run FFmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn library(service: &Service, args: &[&str]) -> Value {
    let mut command = vec!["library"];
    command.extend_from_slice(args);
    service.json(&command).await
}

async fn removed_mounts(service: &Service, db: &PgPool, folder: &Path, movie: &Path) {
    fs::create_dir_all(folder).unwrap();
    for name in ["First (2024).mp4", "Second (2025).mp4"] {
        fs::copy(movie, folder.join(name)).unwrap();
    }
    service
        .failure(&["library", "smb-check"], "unrecognized subcommand")
        .await;
    assert!(
        library(service, &["list"])
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    library(
        service,
        &["add", "foreign", "movies", folder.to_str().unwrap()],
    )
    .await;
    service
        .failure(
            &["library", "scan", "foreign", "--batch-size", "2"],
            "requires network storage",
        )
        .await;
    let result = library(service, &["scan", "foreign", "--probe-limit", "0"]).await;
    assert_eq!(result["files"], 2);
    assert_eq!(result["probes"], 0);
    assert_eq!(result["pending_probes"], 2);
    let files = library(service, &["files", "foreign"]).await;
    assert!(
        files
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file["probed_at"].is_null())
    );
    assert_eq!(
        library(service, &["items", "foreign"])
            .await
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let content = format!("/v1/files/{}/content", files[0]["id"].as_str().unwrap());
    let credentials = service.account("reader", "foreign").await;
    let server = service.start("serve").await;
    let api = Api::login(service, &server, &credentials).await;
    assert_eq!(
        api.range(&content, "bytes=0-31").await,
        fs::read(movie).unwrap()[..32]
    );

    for (probes, pending, changed, field) in [
        // A file that still waits for its probe is checked again too.
        (1, 1, 2, "updated"),
        (1, 0, 1, "updated"),
        (0, 0, 2, "unchanged"),
    ] {
        let result = library(service, &["scan", "foreign", "--probe-limit", "1"]).await;
        assert_eq!(result["probes"], probes, "{result}");
        assert_eq!(result["pending_probes"], pending, "{result}");
        assert_eq!(result[field], changed, "{result}");
    }
    let ids = |files: Value| {
        files
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(library(service, &["files", "foreign"]).await),
        ids(files)
    );

    // Grant checks on indexed files still apply while the bytes are accessible locally.
    service.cli(&["user", "revoke", "reader", "foreign"]).await;
    api.request(Method::GET, &content, None, 404).await;
    sqlx::query("DELETE FROM libraries WHERE name='foreign'")
        .execute(db)
        .await
        .unwrap();
    server.stop().await;
}

async fn network_reads(service: &Service, db: &PgPool, folder: &Path, movie: &Path) {
    fs::create_dir_all(folder.join("Trailers")).unwrap();
    fs::copy(movie, folder.join("Network (2024).mp4")).unwrap();
    fs::copy(movie, folder.join("Trailers/Network (2024)-trailer.mp4")).unwrap();
    library(
        service,
        &["add", "network", "movies", folder.to_str().unwrap()],
    )
    .await;
    let report = library(service, &["scan", "network", "--batch-size", "1"]).await;
    assert_eq!(report["files"], 2);
    assert_eq!(report["pending_probes"], 0);
    assert_eq!(report["invalid_media"], 0);
    let identity: String = sqlx::query_scalar("SELECT c.value FROM libraries_config c JOIN libraries l ON l.id=c.library_id WHERE l.name='network' AND c.key='scan_root_identity'").fetch_one(db).await.unwrap();
    assert!(!identity.is_empty());
    let files = library(service, &["files", "network"]).await;
    let primary = files
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == "Network (2024).mp4")
        .unwrap();
    assert!(
        primary["probe"]["format"]["format_name"]
            .as_str()
            .unwrap()
            .starts_with("mov")
    );
    let report = library(service, &["scan", "network"]).await;
    assert_eq!(report["files"], 2);
    assert_eq!(report["unchanged"], 2);
    let credentials = service.account("network-reader", "network").await;
    let server = service.start("serve").await;
    let api = Api::login(service, &server, &credentials).await;
    let path = format!("/v1/files/{}/content", primary["id"].as_str().unwrap());
    assert_eq!(
        api.range(&path, "bytes=100-4099").await,
        fs::read(movie).unwrap()[100..4100]
    );
    server.stop().await;
}

async fn deferred_probes(service: &Service, db: &PgPool, root: &Path, sample: &Path) {
    let album = root.join("Sample Artist/Example Album");
    fs::create_dir_all(&album).unwrap();
    let stale = album.join("00 - Replaced.mp3");
    let original = album.join("01 - Sample.mp3");
    for path in [&stale, &original, &album.join("03 - Different.mp3")] {
        fs::copy(sample, path).unwrap();
    }
    fs::hard_link(&original, album.join("02 - Alias.mp3")).unwrap();
    let id = library(
        service,
        &["add", "pending-music", "music", root.to_str().unwrap()],
    )
    .await;
    let id = id.as_str().unwrap();
    let parsed = Uuid::parse_str(id).unwrap();
    let report = library(service, &["scan", "pending-music", "--probe-limit", "0"]).await;
    assert_eq!(report["pending_probes"], 4);
    assert_eq!(report["identified"], 4);
    let catalog = || {
        sqlx::query_as::<_, (Uuid, String, Uuid, String)>(
            "SELECT i.id,i.xmin::text,m.file_id,f.content_stamp FROM entities i
        JOIN entity_files m ON m.entity_id=i.id JOIN library_files f ON f.id=m.file_id
        WHERE i.library_id=$1 ORDER BY i.id,m.file_id",
        )
        .bind(parsed)
        .fetch_all(db)
    };
    let sonic = || {
        sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT f.id) FROM library_files f JOIN file_streams s ON s.file_id=f.id WHERE f.library_id=$1 AND f.class='primary' AND f.status='ok' AND s.kind='audio' AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed")
            .bind(parsed)
            .fetch_one(db)
    };
    let before = catalog().await.unwrap();
    fs::write(stale, "changed").unwrap();
    let first = library(service, &["probe", "pending-music", "--limit", "2"]).await;
    assert_eq!(first["selected"], 2);
    assert_eq!(first["inspected"], 1);
    assert_eq!(first["rescan_required"], 1);
    assert_eq!(first["more_pending"], true);
    let second = library(service, &["probe", "pending-music", "--limit", "1"]).await;
    assert_eq!(second["inspected"], 0);
    assert_eq!(second["reused"], 1);
    assert_eq!(second["more_pending"], true);
    assert_eq!(sonic().await.unwrap(), 2);
    assert_eq!(catalog().await.unwrap(), before);
    let credentials = service.create_account("probe-admin", true).await;
    let server = service.start("serve").await;
    let endpoint = format!("/v1/admin/libraries/{id}/probes");
    Api::public(service, &server)
        .request(Method::POST, &endpoint, Some(&json!({})), 401)
        .await;
    let api = Api::login(service, &server, &credentials).await;
    api.request(Method::POST, &endpoint, Some(&json!({"limit": 0})), 400)
        .await;
    let queued = api
        .request(Method::POST, &endpoint, Some(&json!({"limit": 1})), 202)
        .await;
    assert_eq!(
        queued,
        library(
            service,
            &["probe", "pending-music", "--limit", "8", "--queue"]
        )
        .await
    );
    server.stop().await;
    let worker = service.start("worker").await;
    let job = queued["job_id"].as_i64().unwrap();
    eventually("probe batch completion", async || {
        let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
            .bind(job)
            .fetch_one(db)
            .await
            .unwrap();
        (state == "completed").then_some(())
    })
    .await;
    let output: Value = sqlx::query_scalar("SELECT metadata->'output' FROM river_job WHERE id=$1")
        .bind(job)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(output["selected"], 1);
    assert_eq!(output["inspected"], 1);
    assert_eq!(output["more_pending"], false);
    worker.stop().await;
    assert_eq!(sonic().await.unwrap(), 3);
    assert_eq!(catalog().await.unwrap(), before);
    let empty = library(service, &["probe", "pending-music", "--limit", "1"]).await;
    assert_eq!(empty["selected"], 0);
    assert_eq!(empty["more_pending"], false);
    let report = library(service, &["scan", "pending-music", "--probe-limit", "0"]).await;
    assert_eq!(report["pending_probes"], 1);
    assert_eq!(report["probes"], 0);
    assert_ne!(
        library(service, &["files", "pending-music"]).await[0]["probe"]["rescan_required"],
        true
    );
}

async fn playback_probe_lock(service: &mut Service, db: &PgPool, root: &Path, movie: &Path) {
    fs::create_dir(root).unwrap();
    fs::copy(movie, root.join("Lock Test (2024).mp4")).unwrap();
    library(
        service,
        &["add", "probe-lock", "movies", root.to_str().unwrap()],
    )
    .await;
    library(service, &["scan", "probe-lock", "--probe-limit", "0"]).await;
    let files = library(service, &["files", "probe-lock"]).await;
    let file = files[0]["id"].as_str().unwrap();
    let credentials = service.account("probe-reader", "probe-lock").await;
    let entered = root.join("entered");
    let release = root.join("release");
    let wrapper = root.join("ffprobe");
    let path = std::env::var_os("PATH").unwrap();
    let system_probe = std::env::split_paths(&path)
        .map(|p| p.join("ffprobe"))
        .find(|p| p.is_file())
        .expect("FFprobe in PATH");
    let override_path = std::env::join_paths(
        std::iter::once(PathBuf::from(root)).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    fs::write(
        &wrapper,
        r#"#!/bin/sh
: > "$HEYA_TEST_PROBE_ENTERED"
remaining=500
while [ "$remaining" -gt 0 ]; do
    if [ -f "$HEYA_TEST_PROBE_RELEASE" ]; then
        exec "$HEYA_TEST_REAL_PROBE" "$@"
    fi
    sleep 0.02
    remaining=$((remaining - 1))
done
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    service.setting("PATH", override_path.into_string().unwrap());
    service.setting("HEYA_TEST_REAL_PROBE", system_probe.to_str().unwrap());
    service.setting("HEYA_TEST_PROBE_ENTERED", entered.to_str().unwrap());
    service.setting("HEYA_TEST_PROBE_RELEASE", release.to_str().unwrap());
    let server = service.start("serve").await;
    for key in [
        "PATH",
        "HEYA_TEST_REAL_PROBE",
        "HEYA_TEST_PROBE_ENTERED",
        "HEYA_TEST_PROBE_RELEASE",
    ] {
        service.clear_setting(key);
    }
    let api = Api::login(service, &server, &credentials).await;
    let endpoint = format!("/v1/files/{file}/plan");
    let body = json!({"preset":"native"});
    let request = api.request(Method::POST, &endpoint, Some(&body), 200);
    let coordinate = async {
        eventually("playback enters FFprobe", async || {
            entered.exists().then_some(())
        })
        .await;
        let report = library(service, &["probe", "probe-lock", "--limit", "1"]).await;
        assert_eq!(report["busy"], 1);
        assert_eq!(report["inspected"], 0);
        assert_eq!(report["more_pending"], true);
        let inventory = async {
            let mut tx = db.begin().await.unwrap();
            sqlx::query("SELECT id FROM libraries WHERE name='probe-lock' FOR UPDATE")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("SELECT pg_sleep(3) /* probe-lock */")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("SELECT id FROM library_files WHERE id=$1 FOR UPDATE NOWAIT")
                .bind(Uuid::parse_str(file).unwrap())
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        };
        let release_probe = async {
            eventually("inventory holds the library lock", async || {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE wait_event='PgSleep' AND query LIKE '%probe-lock%')").fetch_one(db).await.unwrap();
                waiting.then_some(())
            }).await;
            fs::write(&release, "").unwrap();
            eventually("playback waits on the library lock", async || {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE wait_event_type='Lock' AND query LIKE '%FOR UPDATE OF l%')").fetch_one(db).await.unwrap();
                waiting.then_some(())
            }).await;
        };
        tokio::join!(inventory, release_probe);
    };
    let (result, ()) = tokio::join!(request, coordinate);
    assert_eq!(result["action"], "direct");
    server.stop().await;
    assert_eq!(
        library(service, &["probe", "probe-lock", "--limit", "1"]).await["selected"],
        0
    );
}
