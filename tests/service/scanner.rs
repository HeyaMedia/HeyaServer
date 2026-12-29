use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually, eventually_within};

const WAIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_millis(100);
const SIDECARS: [&str; 7] = [
    "Batman Returns (1992).en.forced.srt",
    "Batman Returns (1992).da.idx",
    "Batman Returns (1992).da.sub",
    "Batman Returns (1992).bif",
    "Batman Returns (1992).trickplay/320/0.jpg",
    "poster.jpg",
    "backdrop-1.jpg",
];

fn path(file: &Path) -> &str {
    file.to_str().unwrap()
}
fn rows(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

async fn library(service: &Service, args: &[&str]) -> Value {
    let mut command = vec!["library"];
    command.extend(args);
    service.json(&command).await
}

async fn add(service: &Service, name: &str, kind: &str, root: &Path) -> Uuid {
    text(&library(service, &["add", name, kind, path(root)]).await)
        .parse()
        .unwrap()
}

async fn count(db: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

pub(super) async fn completed(db: &PgPool, job: &Value) {
    let job = job.as_i64().unwrap();
    eventually("inventory job completed", async || {
        let state: String = sqlx::query_scalar("SELECT state::text FROM river_job WHERE id=$1")
            .bind(job)
            .fetch_one(db)
            .await
            .unwrap();
        (state == "completed").then_some(())
    })
    .await;
}

pub(super) async fn processed(db: &PgPool, library: Uuid) {
    eventually_within(WAIT, POLL, "library processing complete", async || {
        let complete: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM task_runs WHERE record_type='task' AND library_id=$1 AND task='library_scan' AND outcome='completed')
            AND NOT EXISTS(SELECT FROM library_files WHERE library_id=$1 AND status<>'missing'
                AND (inspection_pending OR verification_needed))
            AND NOT EXISTS(SELECT FROM river_job WHERE kind='library_process' AND args->>'id'=$1::uuid::text
                AND state IN ('available','scheduled','running','retryable','pending'))").bind(library).fetch_one(db).await.unwrap();
        complete.then_some(())
    }).await;
}

pub(super) async fn processing(db: &PgPool, paused: bool) {
    if paused {
        // The worker has not necessarily registered the queue yet.
        sqlx::query(
            "INSERT INTO river_queue(name,paused_at) VALUES('library_processing',now())
            ON CONFLICT(name) DO UPDATE SET paused_at=EXCLUDED.paused_at",
        )
        .execute(db)
        .await
        .unwrap();
    } else {
        // Resume as an administrator does. A bare UPDATE misses River's notification.
        let jobs = riverqueue::Client::builder(db.clone()).build().unwrap();
        jobs.queues().resume("library_processing").await.unwrap();
    }
}

async fn process_count(db: &PgPool) -> i64 {
    count(
        db,
        "SELECT count(*) FROM river_job WHERE kind='library_process'",
    )
    .await
}

fn executable(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
        .unwrap_or_else(|| panic!("{name} on PATH"))
}

fn write_program(file: &Path, script: &str) {
    fs::write(file, script).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

fn wrap_tools(service: &mut Service, tools: &Path) {
    fs::create_dir(tools).unwrap();
    for (name, env) in [
        ("ffprobe", "SCAN_REAL_PROBE"),
        ("ffmpeg", "SCAN_REAL_FFMPEG"),
    ] {
        service.setting(env, path(&executable(name)));
        write_program(
            &tools.join(name),
            &format!(
                r#"#!/bin/sh
# A question about what the tool can do reads no file.
case "$*" in *"-h filter="*|"-hide_banner -filters") exec "${env}" "$@";; esac
printf '%s\n' '{name}' >>"$SCAN_TEST_TOOLS/reads"
for target; do :; done
case "$target" in *"A Change (2020).mp4")
    touch "$SCAN_TEST_TOOLS/started"
    elapsed=0
    while [ ! -e "$SCAN_TEST_TOOLS/continue" ] && [ "$elapsed" -lt 600 ]; do
        sleep 0.05
        elapsed=$((elapsed+1))
    done
    [ -e "$SCAN_TEST_TOOLS/continue" ] || exit 1;;
esac
exec "${env}" "$@"
"#
            ),
        );
    }
    let search = std::env::var_os("PATH").expect("PATH");
    let paths = std::env::join_paths(
        std::iter::once(tools.to_path_buf()).chain(std::env::split_paths(&search)),
    )
    .unwrap();
    service.setting("SCAN_TEST_TOOLS", path(tools));
    service.setting("PATH", paths.to_str().unwrap());
}

fn reads(tools: &Path) -> Vec<String> {
    fs::read_to_string(tools.join("reads"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn titles(items: &Value) -> BTreeSet<&str> {
    rows(items).iter().map(|row| text(&row["title"])).collect()
}

struct Scanner<'a> {
    service: &'a Service,
    db: &'a PgPool,
    scratch: &'a Path,
    media: &'a Path,
    tools: &'a Path,
}

impl Scanner<'_> {
    async fn concurrent_scan(&self) {
        let Scanner {
            service,
            db,
            scratch,
            media,
            tools,
        } = *self;
        let root = scratch.join("Screen");
        let movie = root.join("Batman Returns (1992)");
        fs::create_dir_all(&movie).unwrap();
        let changing = root.join("A Change (2020).mp4");
        fs::copy(media, &changing).unwrap();
        fs::copy(media, movie.join("Batman Returns (1992).mp4")).unwrap();
        fs::write(
            root.join("Bad Video (2024).mp4"),
            b"invalid media fixture\n".repeat(10),
        )
        .unwrap();
        for name in SIDECARS {
            let target = movie.join(name);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, b"sidecar fixture").unwrap();
        }
        fs::write(movie.join("movie.nfo"), "<movie><title>The Boondock Saints</title><year>1999</year><tmdbid>8374</tmdbid></movie>").unwrap();
        let change = root.join("A Change (2020).nfo");
        let nfo = |title| {
            format!(
                "<movie><title>{title}</title><originaltitle>A Change</originaltitle><year>2020</year></movie>"
            )
        };
        fs::write(&change, nfo("Before the edit")).unwrap();
        let id = add(service, "screen", "movies", &root).await;
        service
            .cli(&["library", "configure", "screen", "--enrich", "true"])
            .await;
        let credentials = service.account("scanner-viewer", "screen").await;
        let admin = service.create_account("scanner-admin", true).await;
        processing(db, true).await;
        let server = service.start("serve").await;
        let admin = Api::login(service, &server, &admin).await;
        let endpoint = format!("/v1/admin/libraries/{id}/scans");
        let queue = async || {
            admin
                .request(Method::POST, &endpoint, Some(&json!({})), 202)
                .await
        };
        let queued = queue().await;
        assert_eq!(
            library(service, &["scan", "screen", "--queue"]).await,
            queued
        );
        let worker = service.start("worker").await;
        completed(db, &queued["job_id"]).await;
        let scanned = admin
            .get(&format!("/v1/admin/scans?job_id={}", queued["job_id"]))
            .await;
        assert_eq!(scanned.as_array().unwrap().len(), 1);
        assert_eq!(scanned[0]["outcome"], "completed");
        assert_eq!(
            scanned[0]["summary"],
            "12 files observed, 5 awaiting processing"
        );
        assert_eq!(reads(tools), [""; 0]);
        assert_eq!(
            count(
                db,
                "SELECT count(*) FROM library_files_details WHERE starts_with(key,'nfo_')"
            )
            .await,
            0
        );
        assert!(rows(&library(service, &["items", "screen"]).await).is_empty());
        assert_eq!(process_count(db).await, 1);
        worker.stop().await;
        processing(db, false).await;
        let worker = service.start("worker").await;
        eventually("first probe blocked", async || {
            tools.join("started").exists().then_some(())
        })
        .await;
        fs::write(&change, nfo("After the edit")).unwrap();
        let next = queue().await;
        completed(db, &next["job_id"]).await;
        let state = admin.get("/v1/admin/libraries").await;
        assert_eq!(state[0]["last_scan"]["outcome"], "completed");
        let summary = state[0]["last_scan"]["summary"].as_str().unwrap();
        assert!(
            summary.ends_with("awaiting processing")
                && !summary.ends_with(" 0 awaiting processing"),
            "{summary}"
        );
        assert_eq!(process_count(db).await, 1);
        // Videos are listed from their names and hints while inspection is still running.
        // The edited film may still be waiting for its pending sidecar.
        eventually("videos listed before inspection", async || {
            let items = library(service, &["items", "screen"]).await;
            let listed = titles(&items);
            (listed.contains("Bad Video") && listed.contains("Batman Returns")).then_some(())
        })
        .await;
        fs::write(tools.join("continue"), []).unwrap();
        processed(db, id).await;
        let items = library(service, &["items", "screen"]).await;
        assert_eq!(
            titles(&items),
            BTreeSet::from(["After the edit", "Bad Video", "Batman Returns"])
        );
        let batman = rows(&items)
            .iter()
            .find(|row| row["title"] == "Batman Returns")
            .unwrap();
        assert_eq!(batman["ids"], json!({}));
        assert_eq!(count(db, "SELECT count(*) FROM entities e JOIN entity_metadata m ON m.entity_id=e.id WHERE e.available AND e.title ~ 'Boondock|8374|Before the edit'").await, 0);
        assert_eq!(
            count(
                db,
                "SELECT count(*) FROM entities e JOIN entity_metadata m ON m.entity_id=e.id WHERE e.available AND e.title='Batman Returns'"
            )
            .await,
            1
        );
        let files = library(service, &["files", "screen"]).await;
        let by_name: BTreeMap<_, _> = rows(&files)
            .iter()
            .map(|row| {
                (
                    Path::new(text(&row["path"]))
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    row,
                )
            })
            .collect();
        let film = by_name["Batman Returns (1992).mp4"];
        assert_eq!(film["last_error"], "sidecar_conflict");
        assert!(!rows(&film["probe"]["streams"]).is_empty());
        assert_eq!(
            by_name["Bad Video (2024).mp4"]["probe"]["error"],
            "invalid_media"
        );
        let companions: BTreeMap<_, _> = rows(&film["companions"])
            .iter()
            .map(|row| (text(&row["path"]).split_once('/').unwrap().1, row))
            .collect();
        assert_eq!(
            companions.keys().copied().collect::<BTreeSet<_>>(),
            SIDECARS.into_iter().chain(["movie.nfo"]).collect()
        );
        assert_eq!(companions[SIDECARS[0]]["forced"], true);
        assert_eq!(companions[SIDECARS[0]]["language"], "en");
        assert_eq!(companions[SIDECARS[1]]["language"], "da");
        let viewer = Api::login(service, &server, &credentials).await;
        let found = viewer.get("/v1/browse?view=search&q=Batman").await;
        assert!(
            rows(&found["items"])
                .iter()
                .any(|row| row["id"] == batman["id"])
        );
        let content = format!("/v1/files/{}/content", text(&film["id"]));
        assert_eq!(
            viewer.range(&content, "bytes=0-31").await,
            fs::read(media).unwrap()[..32]
        );
        let before = reads(tools);
        let jobs = process_count(db).await;
        let unchanged = library(service, &["scan", "screen", "--queue"]).await;
        completed(db, &unchanged["job_id"]).await;
        assert_eq!(reads(tools), before);
        assert_eq!(process_count(db).await, jobs);
        worker.stop().await;
        server.stop().await;

        fs::write(&change, "<movie>").unwrap();
        let report = library(service, &["scan", "screen"]).await;
        assert_eq!(report["invalid_sidecars"], 1);
        assert_eq!(report["probes"], 0);
        assert_eq!(reads(tools), before);
        assert!(titles(&library(service, &["items", "screen"]).await).contains("A Change"));
        fs::remove_file(change).unwrap();
        fs::remove_file(movie.join(SIDECARS[0])).unwrap();
        assert_eq!(library(service, &["scan", "screen"]).await["missing"], 2);
        let updated = library(service, &["files", "screen"]).await;
        let updated = rows(&updated)
            .iter()
            .find(|row| row["id"] == film["id"])
            .unwrap();
        assert_eq!(rows(&updated["companions"]).len(), companions.len() - 1);
        assert_eq!(reads(tools), before);
        let extras = root.join("Extras");
        fs::create_dir(&extras).unwrap();
        fs::rename(&changing, extras.join(changing.file_name().unwrap())).unwrap();
        assert_eq!(library(service, &["scan", "screen"]).await["moved"], 1);
        assert_eq!(
            titles(&library(service, &["items", "screen"]).await),
            BTreeSet::from(["Batman Returns", "Bad Video"])
        );
    }

    async fn recovery(&self) {
        let Scanner {
            service,
            db,
            scratch,
            media,
            tools,
        } = *self;
        let root = scratch.join("Limits");
        fs::create_dir(&root).unwrap();
        for name in ["First (2020).mp4", "Second (2021).mp4", "Third (2022).mp4"] {
            fs::copy(media, root.join(name)).unwrap();
        }
        add(service, "limits", "movies", &root).await;
        processing(db, true).await;
        let worker = service.start("worker").await;
        let job = library(service, &["scan", "limits", "--queue"]).await;
        completed(db, &job["job_id"]).await;
        worker.stop().await;
        let before = reads(tools).len();
        let zero = library(service, &["scan", "limits", "--probe-limit", "0"]).await;
        assert_eq!(zero["identified"], 3);
        assert_eq!(zero["pending_probes"], 3);
        assert_eq!(zero["probes"], 0);
        assert_eq!(reads(tools).len(), before);
        let one = library(service, &["scan", "limits", "--probe-limit", "1"]).await;
        assert_eq!(one["probes"], 1);
        assert_eq!(one["pending_probes"], 2);
        assert_eq!(reads(tools).len(), before + 1);
        let unread = "SELECT count(*) FROM library_files f JOIN libraries l ON l.id=f.library_id
             WHERE l.name='limits' AND f.probed_at IS NULL";
        assert_eq!(count(db, unread).await, 2);
        assert_eq!(rows(&library(service, &["items", "limits"]).await).len(), 3);
        processing(db, false).await;
        // A later full scan resumes the probes that the limit left.
        assert_eq!(library(service, &["scan", "limits"]).await["probes"], 2);
        assert_eq!(count(db, unread).await, 0);
        assert_eq!(reads(tools).len(), before + 3);
        assert_eq!(
            library(service, &["scan", "limits", "--verify"]).await["decode_checks"],
            3
        );
        assert_eq!(
            library(service, &["scan", "limits", "--verify"]).await["decode_checks"],
            0
        );
        assert_eq!(
            library(service, &["scan", "limits", "--reprobe"]).await["probes"],
            3
        );
    }

    async fn aliases(&self) {
        let Scanner {
            service,
            scratch,
            media,
            tools,
            ..
        } = *self;
        let root = scratch.join("Aliases");
        fs::create_dir(&root).unwrap();
        let first = root.join("First (2020).mp4");
        fs::copy(media, &first).unwrap();
        for n in 0..65 {
            fs::hard_link(&first, root.join(format!("Alias {n:02} (2021).mp4"))).unwrap();
        }
        add(service, "aliases", "movies", &root).await;
        let before = reads(tools).len();
        let report = library(service, &["scan", "aliases"]).await;
        assert_eq!(report["probes"], 1);
        assert_eq!(report["identified"], 66);
        assert_eq!(reads(tools).len(), before + 1);
        let report = library(service, &["scan", "aliases", "--reprobe", "--verify"]).await;
        assert_eq!(report["probes"], 1);
        assert_eq!(report["decode_checks"], 1);
        assert_eq!(reads(tools).len(), before + 3);
        assert_eq!(library(service, &["scan", "aliases"]).await["probes"], 0);
    }

    async fn automation(&self) {
        let Scanner {
            service,
            db,
            scratch,
            media,
            tools,
        } = *self;
        let root = scratch.join("Automated");
        fs::create_dir(&root).unwrap();
        fs::copy(media, root.join("Scheduled (2024).mp4")).unwrap();
        let id = add(service, "automated", "movies", &root).await;
        service
            .cli(&["library", "configure", "automated", "--scheduled", "true"])
            .await;
        let worker = service.start("worker").await;
        service.cli(&["cron", "run", "library_scan"]).await;
        processed(db, id).await;
        assert_eq!(
            titles(&library(service, &["items", "automated"]).await),
            BTreeSet::from(["Scheduled"])
        );
        sqlx::query("INSERT INTO libraries_config(library_id,key,value) VALUES($1,'watch','true')")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        fs::copy(media, root.join("Watched (2026).mp4")).unwrap();
        eventually_within(WAIT, POLL, "watched movie published", async || {
            let items = library(service, &["items", "automated"]).await;
            (titles(&items) == BTreeSet::from(["Scheduled", "Watched"])).then_some(())
        })
        .await;
        processed(db, id).await;
        worker.stop().await;
        let before = reads(tools);
        assert_eq!(library(service, &["scan", "automated"]).await["probes"], 0);
        assert_eq!(reads(tools), before);
    }

    async fn retries(&self, database: &str) {
        let Scanner {
            service,
            db,
            scratch,
            media,
            ..
        } = *self;
        let root = scratch.join("Retries");
        fs::create_dir(&root).unwrap();
        for name in ["Recover (2024).mp4", "Exhausted (2024).mp4"] {
            fs::copy(media, root.join(name)).unwrap();
        }
        let id = add(service, "retries", "movies", &root).await;
        processing(db, true).await;
        let worker = service.start("worker").await;
        let job = library(service, &["scan", "retries", "--queue"]).await;
        completed(db, &job["job_id"]).await;
        worker.stop().await;
        sqlx::query("UPDATE library_files SET retry_count=3 WHERE library_id=$1 AND path='Exhausted (2024).mp4'").bind(id).execute(db).await.unwrap();
        processing(db, false).await;
        let tools = scratch.join("unreliable");
        fs::create_dir(&tools).unwrap();
        write_program(&tools.join("ffprobe"), "#!/nonexistent/ffprobe\n");
        let mut unreliable = Service::new(database.to_owned());
        unreliable.setting("PATH", path(&tools));
        unreliable.setting("SCAN_REAL_PROBE", path(&executable("ffprobe")));
        let worker = unreliable.start("worker").await;
        eventually("both failed probes recorded", async || {
            let failures: i64 = sqlx::query_scalar("SELECT count(*) FROM library_files WHERE library_id=$1 AND last_error='inspection_failed'").bind(id).fetch_one(db).await.unwrap();
            (failures == 2).then_some(())
        }).await;
        let waiting: (i32, bool) = sqlx::query_as("SELECT retry_count,inspection_pending FROM library_files WHERE library_id=$1 AND path='Recover (2024).mp4'").bind(id).fetch_one(db).await.unwrap();
        let exhausted: (i32, bool) = sqlx::query_as("SELECT retry_count,NOT inspection_pending FROM library_files WHERE library_id=$1 AND path='Exhausted (2024).mp4'").bind(id).fetch_one(db).await.unwrap();
        assert_eq!(waiting, (1, true));
        assert_eq!(exhausted, (4, true));
        let replacement = tools.join("replacement");
        write_program(
            &replacement,
            "#!/bin/sh\nexec \"$SCAN_REAL_PROBE\" \"$@\"\n",
        );
        fs::rename(replacement, tools.join("ffprobe")).unwrap();
        processed(db, id).await;
        assert_eq!(
            titles(&library(service, &["items", "retries"]).await),
            BTreeSet::from(["Recover"])
        );
        worker.stop().await;
        let report = library(service, &["scan", "retries"]).await;
        // A scan retries failed work, also when the file has not changed.
        assert_eq!(report["processing_failed"], 0);
        assert_eq!(report["probes"], 1);
        assert_eq!(
            titles(&library(service, &["items", "retries"]).await),
            BTreeSet::from(["Exhausted", "Recover"])
        );
        let report = library(service, &["scan", "retries", "--reprobe"]).await;
        assert_eq!(report["processing_failed"], 0);
        assert_eq!(report["probes"], 2);
    }

    async fn music(&self) {
        let Scanner {
            service,
            db,
            scratch,
            ..
        } = *self;
        let root = scratch.join("Music");
        let album = root.join("Path Artist/Path Album (2020)");
        fs::create_dir_all(&album).unwrap();
        let file = album.join("01 - Filename.flac");
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=440",
                "-t",
                "1",
                "-metadata",
                "title=Tagged Title",
                "-metadata",
                "artist=Tagged Artist",
                "-metadata",
                "album=Tagged Album",
                "-metadata",
                "track=1",
                "-metadata",
                "LYRICS=[00:00.00]Embedded line",
            ],
            &file,
        )
        .await;
        let lyrics = file.with_extension("lrc");
        fs::write(&lyrics, "[00:00.00]Sidecar line\n").unwrap();
        let id = add(service, "synthetic-tags", "music", &root).await;
        sqlx::query("INSERT INTO river_queue(name,paused_at) VALUES('sonic',now()) ON CONFLICT(name) DO UPDATE SET paused_at=excluded.paused_at")
            .execute(db).await.unwrap();
        assert_eq!(
            library(service, &["scan", "synthetic-tags", "--probe-limit", "0"]).await["probes"],
            0
        );
        assert_eq!(
            titles(&library(service, &["items", "synthetic-tags"]).await),
            BTreeSet::from(["Filename", "Path Album", "Path Artist"])
        );
        assert_eq!(
            library(service, &["probe", "synthetic-tags", "--limit", "1"]).await["inspected"],
            1
        );
        let items = library(service, &["items", "synthetic-tags"]).await;
        assert_eq!(
            titles(&items),
            BTreeSet::from(["Tagged Title", "Tagged Album", "Tagged Artist"])
        );
        let status = service.json(&["sonic", "status"]).await;
        let eligibility = rows(&status)
            .iter()
            .find(|row| row["library_id"] == id.to_string())
            .unwrap();
        assert_eq!(eligibility["eligible"], 1);
        assert_eq!(eligibility["analyzed"], 0);
        // Files list in ID order, so pick the audio file by its class.
        let files = library(service, &["files", "synthetic-tags"]).await;
        let audio = rows(&files)
            .iter()
            .find(|row| row["class"] == "primary")
            .unwrap();
        assert_eq!(audio["probe"]["music"]["has_lyrics"], true);
        let credentials = service.account("lyrics-reader", "synthetic-tags").await;
        let running = service.start("serve").await;
        let api = Api::login(service, &running, &credentials).await;
        let track = rows(&items)
            .iter()
            .find(|row| row["title"] == "Tagged Title")
            .unwrap();
        let endpoint = format!("/v1/items/{}/lyrics", text(&track["id"]));
        assert_eq!(api.get(&endpoint).await[0]["text"], "Sidecar line");
        // Reading does not wait for the file to be marked as missing.
        fs::write(&lyrics, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(api.get(&endpoint).await[0]["text"], "Embedded line");
        fs::remove_file(lyrics).unwrap();
        assert_eq!(api.get(&endpoint).await[0]["text"], "Embedded line");
        let scan = library(service, &["scan", "synthetic-tags"]).await;
        assert_eq!((&scan["probes"], &scan["missing"]), (&json!(0), &json!(1)));
        assert_eq!(api.get(&endpoint).await[0]["text"], "Embedded line");
        running.stop().await;
    }
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL and FFmpeg"]
async fn inventory_processing_recovery_and_automation() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url.clone());
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path();
    let media = scratch.join("synthetic.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180:d=2",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
        ],
        &media,
    )
    .await;
    let tools = scratch.join("tools");
    wrap_tools(&mut service, &tools);
    let scanner = Scanner {
        service: &service,
        db: &db,
        scratch,
        media: &media,
        tools: &tools,
    };
    scanner.concurrent_scan().await;
    scanner.recovery().await;
    scanner.aliases().await;
    scanner.automation().await;
    scanner.retries(&url).await;
    scanner.music().await;
}

/// Each path is read in a step of its own, and the steps of a job share what
/// they read.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, and FFmpeg"]
async fn hard_links_on_two_paths_are_read_once() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));
    let film = first.join("Twice (2000)/Twice (2000).mp4");
    let link = second.join("Twice (2000)/Twice (2000).mp4");
    for file in [&film, &link] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x48:r=2:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
        &film,
    )
    .await;
    fs::hard_link(&film, &link).unwrap();
    let tools = scratch.path().join("tools");
    wrap_tools(&mut service, &tools);
    let id = add(&service, "twice", "movies", &first).await;
    service
        .cli(&["library", "add-path", "twice", path(&second)])
        .await;
    processing(&db, true).await;
    let queued = library(&service, &["scan", "twice", "--queue"]).await;
    let worker = service.start("worker").await;
    completed(&db, &queued["job_id"]).await;
    processing(&db, false).await;
    processed(&db, id).await;
    worker.stop().await;
    let probes = reads(&tools)
        .iter()
        .filter(|tool| *tool == "ffprobe")
        .count();
    assert_eq!(probes, 1, "{:?}", reads(&tools));
}
