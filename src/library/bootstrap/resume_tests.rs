use std::{fs, path::Path};

use super::*;
use crate::library::Kind;

fn episode(root: &Path, branch: &str, number: u16) -> String {
    let relative = format!("{branch}/Season 01/Disc 01/Show.S01E{number:03}.mkv");
    let file = root.join(&relative);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    // Contents are irrelevant to inventory. No readers run in this test.
    fs::write(file, b"synthetic SMB media").unwrap();
    relative
}

async fn scan_run(conn: &mut PgConnection, id: uuid::Uuid) -> Result<i64> {
    Ok(
        sqlx::query_scalar("INSERT INTO scan_run(library_id) VALUES($1) RETURNING id")
            .bind(id)
            .fetch_one(conn)
            .await?,
    )
}

fn options() -> Options {
    Options {
        batch_size: 2,
        restart: false,
    }
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database and HEYA_SMB_BOOTSTRAP_TEST_DB"]
async fn smb_bootstrap_reconciles_churn_and_resumes_interrupted_checkpoints() -> Result<()> {
    let pool = sqlx::PgPool::connect(&std::env::var("HEYA_SMB_BOOTSTRAP_TEST_DB")?).await?;
    crate::db::migrate(&pool).await?;
    let mut conn = pool.acquire().await?;

    let scratch = tempfile::tempdir()?;
    let root = scratch.path().canonicalize()?.join("Foreign");
    fs::create_dir(&root)?;
    let first = episode(&root, "A Changing", 1);
    for number in 1..=260 {
        episode(&root, "B Stable", number);
    }
    episode(&root, "C Old", 1);
    let id = uuid::Uuid::new_v4();
    let library = Library {
        id,
        name: "Synthetic SMB bootstrap".into(),
        kind: Kind::Tv,
        root_path: root.to_str().unwrap().to_owned(),
        link_root: None,
        smb_url: Some("smb://test.invalid/share/Foreign".into()),
    };
    sqlx::query("INSERT INTO library(id,name,kind,root_path,smb_url) VALUES($1,$2,$3,$4,$5)")
        .bind(id)
        .bind(&library.name)
        .bind(library.kind)
        .bind(&library.root_path)
        .bind(&library.smb_url)
        .execute(&mut *conn)
        .await?;

    let token = CancellationToken::new();
    let legacy_root = Arc::new(BootstrapRoot::fixture(&library).await?);
    let stable = legacy_root.clone().observe_branch(1, None, &token).await?;
    let stable_fingerprint = stable.fingerprint.clone();
    sqlx::query("INSERT INTO library_bootstrap(library_id,root_stamp,next_entry) VALUES($1,$2,3)")
        .bind(id)
        .bind(&legacy_root.manifest)
        .execute(&mut *conn)
        .await?;
    // The branch spans multiple legacy chunks. Its original root generation
    // becomes obsolete before the resumed invocation even starts.
    for (part, files) in stable.snapshot.files.chunks(CHUNK_FILES).enumerate() {
        let files = files.iter().map(StagedFile::stage).collect::<Vec<_>>();
        sqlx::query("INSERT INTO library_bootstrap_chunk VALUES($1,0,$2,$3,'{}')")
            .bind(id)
            .bind(part as i32)
            .bind(Json(files))
            .execute(&mut *conn)
            .await?;
    }
    episode(&root, "D New", 1);
    let first_run = scan_run(&mut conn, id).await?;
    let stopped = CancellationToken::new();
    let result = stage_from(
        &mut conn,
        &library,
        first_run,
        options(),
        &stopped,
        BootstrapRoot::fixture(&library).await?,
        |name| {
            assert_eq!(name, "A Changing");
            stopped.cancel();
        },
    )
    .await;
    assert!(result.err().unwrap().to_string().contains("cancelled"));
    let named: Vec<String> =
        sqlx::query_scalar("SELECT name FROM library_bootstrap_branch WHERE library_id=$1")
            .bind(id)
            .fetch_all(&mut *conn)
            .await?;
    assert_eq!(named, ["A Changing"]);
    let mut incomplete = Snapshot::default();
    incomplete
        .skipped
        .insert("B Stable/Season 01".into(), SkipReason::MissingName);
    assert!(hides_saved_paths(&mut conn, id, "B Stable", &incomplete, false).await?);

    let resumed = scan_run(&mut conn, id).await?;
    let mut visited = HashMap::<String, usize>::new();
    let mut order = Vec::new();
    let parent_stamp = fs::metadata(root.join("A Changing"))?.modified()?;
    let (_, snapshot) = stage_from(
        &mut conn,
        &library,
        resumed,
        options(),
        &token,
        BootstrapRoot::fixture(&library).await?,
        |name| {
            *visited.entry(name.into()).or_default() += 1;
            order.push(name.to_owned());
            if name == "B Stable" {
                fs::remove_file(root.join(&first)).unwrap();
                episode(&root, "A Changing", 2);
                // Only the deepest directory generation reflects this change.
                assert_eq!(
                    fs::metadata(root.join("A Changing"))
                        .unwrap()
                        .modified()
                        .unwrap(),
                    parent_stamp
                );
                fs::rename(root.join("C Old"), root.join("C Renamed")).unwrap();
                episode(&root, "E Added", 1);
            }
        },
    )
    .await?;
    assert_eq!(&order[..4], ["C Old", "D New", "A Changing", "B Stable"]);
    assert_eq!(visited["A Changing"], 2);
    assert_eq!(visited["B Stable"], 1);
    assert_eq!(visited["C Old"], 1);
    assert_eq!(visited["C Renamed"], 1);
    assert_eq!(visited["D New"], 1);
    assert_eq!(visited["E Added"], 1);
    assert_eq!(snapshot.files.len(), 264);
    assert!(
        !snapshot
            .files
            .iter()
            .any(|file| file.path == first || file.path.starts_with("C Old/"))
    );
    for prefix in ["A Changing/", "C Renamed/", "D New/", "E Added/"] {
        assert!(
            snapshot
                .files
                .iter()
                .any(|file| file.path.starts_with(prefix))
        );
    }
    let (unchanged, stable_xmin): (String, String) = sqlx::query_as(
        "SELECT fingerprint,xmin::text FROM library_bootstrap_branch WHERE library_id=$1 AND name='B Stable'",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(unchanged, stable_fingerprint);
    let original: (String, i64, i64) = sqlx::query_as(
        "SELECT root_stamp,next_entry,(SELECT count(*) FROM library_bootstrap_chunk WHERE library_id=$1)
         FROM library_bootstrap WHERE library_id=$1",
    ).bind(id).fetch_one(&mut *conn).await?;
    assert_eq!(original, (legacy_root.manifest.clone(), 3, 2));
    require_empty(&mut conn, id).await?;
    incomplete.skipped.clear();
    incomplete
        .skipped
        .insert("A Changing/Season 01".into(), SkipReason::CaseCollision);
    assert!(hides_saved_paths(&mut conn, id, "A Changing", &incomplete, true).await?);

    let unsettled = scan_run(&mut conn, id).await?;
    let mut count = 0;
    let mut stable_checks = 0;
    let outcome = stage_from(
        &mut conn,
        &library,
        unsettled,
        options(),
        &token,
        BootstrapRoot::fixture(&library).await?,
        |name| {
            if name == "B Stable" {
                stable_checks += 1;
            }
            if name == "A Changing" {
                count += 1;
                episode(&root, "A Changing", 10 + count as u16);
            }
        },
    )
    .await;
    assert!(
        outcome
            .err()
            .unwrap()
            .to_string()
            .contains("did not settle")
    );
    assert_eq!(count, MAX_ROUNDS);
    assert_eq!(stable_checks, 1);
    let unchanged_xmin: String = sqlx::query_scalar(
        "SELECT xmin::text FROM library_bootstrap_branch WHERE library_id=$1 AND name='B Stable'",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(stable_xmin, unchanged_xmin);
    require_empty(&mut conn, id).await?;

    let final_run = scan_run(&mut conn, id).await?;
    let (publication, snapshot) = stage_from(
        &mut conn,
        &library,
        final_run,
        options(),
        &token,
        BootstrapRoot::fixture(&library).await?,
        |_| {},
    )
    .await?;
    assert_eq!(snapshot.files.len(), 264 + MAX_ROUNDS);
    publication.finish(&token).await?;
    episode(&root, "A Changing", 52);
    let error = publication.finish(&token).await.unwrap_err();
    assert!(error.to_string().contains("changed before publication"));
    require_empty(&mut conn, id).await?;

    fs::rename(&root, scratch.path().join("Old mounted root"))?;
    fs::create_dir(&root)?;
    let replaced = scan_run(&mut conn, id).await?;
    let outcome = stage_from(
        &mut conn,
        &library,
        replaced,
        options(),
        &token,
        BootstrapRoot::fixture(&library).await?,
        |_| {},
    )
    .await;
    assert!(
        outcome
            .err()
            .unwrap()
            .to_string()
            .contains("root identity changed")
    );
    let preserved: i64 =
        sqlx::query_scalar("SELECT count(*) FROM library_bootstrap_branch WHERE library_id=$1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(preserved, 6);
    require_empty(&mut conn, id).await?;
    Ok(())
}
