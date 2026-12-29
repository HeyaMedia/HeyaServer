use std::fs;
use std::path::Path;

use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, eventually};

async fn song(root: &Path, title: &str, signal: &str) -> std::path::PathBuf {
    let folder = root.join("The Paper Boats/2024 - Harbor");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("{title}.flac"));
    let form = [
        "-f", "lavfi", "-i", signal, "-t", "8", "-ar", "16000", "-ac", "1", "-y",
    ];
    ffmpeg(&form, &file).await;
    file
}

/// An MP3 song in a WAV file, with a name tag in front.
async fn wrapped(root: &Path) {
    let folder = root.join("The Paper Boats/2024 - Harbor");
    let wav = folder.join("wrapped.wav");
    let form = ["-f", "lavfi", "-i", "sine=d=8", "-c:a", "libmp3lame", "-y"];
    ffmpeg(&form, &wav).await;
    let mut bytes = b"ID3\x03\0\0\0\0\x01\0".to_vec();
    bytes.extend([0; 128]);
    bytes.extend(fs::read(&wav).unwrap());
    fs::remove_file(wav).unwrap();
    fs::write(folder.join("04 - Wrapped.mp3"), bytes).unwrap();
}

async fn queue(db: &PgPool) {
    sqlx::query(
        "INSERT INTO river_job(state,queue,kind,args,max_attempts)
         SELECT 'available','audio_preparation',kind,
             jsonb_build_object('library_id',library_id,'item_id',id,'stamp',content_stamp),3
         FROM library_files,unnest(ARRAY['track_loudness','track_fingerprint']) kind",
    )
    .execute(db)
    .await
    .unwrap();
}

/// Silence and damage are results: one try, no failure, and a list of what
/// should be replaced.
#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and FFprobe"]
async fn songs_that_cannot_be_measured_are_noted_once() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let media = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    song(
        media.path(),
        "01 - Tone",
        "sine=frequency=440:sample_rate=16000",
    )
    .await;
    song(media.path(), "02 - Pause", "anullsrc").await;
    let broken = song(media.path(), "03 - Broken", "anoisesrc=color=pink:seed=1").await;
    let mut bytes = fs::read(&broken).unwrap();
    let from = bytes.len() / 5;
    bytes[from..].fill(0);
    fs::write(&broken, bytes).unwrap();
    wrapped(media.path()).await;
    service.cli(&["migrate"]).await;
    let root = media.path().to_str().unwrap();
    service
        .cli(&["library", "add", "music", "music", root])
        .await;
    service.cli(&["library", "scan", "music"]).await;
    let owner = service.create_account("owner", true).await;
    let server = service.start("serve").await;
    let api = Api::login(&service, &server, &owner).await;
    queue(&db).await;
    let worker = service.start("worker").await;
    let jobs = async |states: &str| -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM river_job WHERE kind IN ('track_loudness','track_fingerprint')
               AND {states}"
        )))
        .fetch_one(&db)
        .await
        .unwrap()
    };
    eventually("all songs are measured", async || {
        (jobs("state NOT IN ('completed','discarded')").await == 0).then_some(())
    })
    .await;
    assert_eq!(jobs("(state='discarded' OR attempt>1)").await, 0);
    let noted: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT substr(split_part(f.path,'/',3),6,5),u.result,
             ARRAY(SELECT s.step FROM file_steps s WHERE s.file_id=f.id AND s.state='unfit' ORDER BY 1)
         FROM steps u JOIN library_files f ON u.family='diagnosis' AND f.id=u.file_id ORDER BY f.path",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(noted.len(), 2, "{noted:?}");
    let measured: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files WHERE path LIKE '%Wrapped.mp3')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(measured);
    assert_eq!(
        noted[0],
        (
            "Pause".into(),
            "silent".into(),
            ["beats", "edges", "loudness"].map(Into::into).to_vec()
        )
    );
    // One look is enough: the second job did not try it again.
    assert_eq!((noted[1].1.as_str(), noted[1].2.len()), ("unreadable", 7));

    let library: Uuid = sqlx::query_scalar("SELECT id FROM libraries")
        .fetch_one(&db)
        .await
        .unwrap();
    let list = format!("/v1/admin/libraries/{library}/unmeasured-songs");
    let found = api.get(&list).await;
    assert_eq!(found["total"], 1);
    assert_eq!(found["songs"][0]["title"], "Broken");
    assert_eq!(found["songs"][0]["artist"], "The Paper Boats");
    assert_eq!(found["songs"][0]["result"], "unreadable");
    assert!(!found["songs"][0]["reason"].as_str().unwrap().contains('/'));

    // Another content is another song: it leaves the list.
    sqlx::query("UPDATE library_files SET content_stamp='new' WHERE id=$1::text::uuid")
        .bind(found["songs"][0]["file_id"].as_str().unwrap())
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(api.get(&list).await, json!({"total": 0, "songs": []}));
    worker.stop().await;
    server.stop().await;
}
