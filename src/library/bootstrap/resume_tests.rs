use std::{fs, path::Path};

use super::*;
use crate::library::Kind;

fn episode(root: &Path, branch: &str, number: u16) -> String {
    let relative = format!("{branch}/Season 01/Disc 01/Show.S01E{number:03}.mkv");
    let file = root.join(&relative);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, b"synthetic network media").unwrap();
    relative
}

fn options() -> Options {
    Options {
        batch_size: 2,
        restart: false,
    }
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn bootstrap_reconciles_churn_and_resumes_interrupted_checkpoints() -> Result<()> {
    let postgres = crate::test_postgres::Postgres::start().await;
    let (_, pool) = postgres.database("bootstrap_resume_test").await;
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
    let library = Library {
        id: Uuid::now_v7(),
        name: "Synthetic network bootstrap".into(),
        kind: Kind::Tv,
    };
    let path_id = Uuid::now_v7();
    let other_path_id = Uuid::now_v7();
    sqlx::query("INSERT INTO libraries (id,name,kind) VALUES($1,$2,$3)")
        .bind(library.id)
        .bind(&library.name)
        .bind(library.kind)
        .execute(&mut *conn)
        .await?;
    sqlx::query("INSERT INTO library_paths (id,library_id,path) VALUES($1,$3,$4),($2,$3,$5)")
        .bind(path_id)
        .bind(other_path_id)
        .bind(library.id)
        .bind(root.to_str().unwrap())
        .bind(scratch.path().join("Other").to_str().unwrap())
        .execute(&mut *conn)
        .await?;
    let volume = Volume::fixture(&root);
    let open = || BootstrapRoot::open(&volume, library.kind);
    let token = CancellationToken::new();
    let view = Arc::new(open().await?);
    let stable = view.observe_branch(1, None, &token).await?;
    save_branch(
        &mut conn,
        path_id,
        "B Stable",
        &stable.fingerprint,
        &stable.snapshot,
    )
    .await?;
    // The same top-level name in another configured path has its own checkpoint.
    save_branch(
        &mut conn,
        other_path_id,
        "B Stable",
        "other root",
        &Snapshot::default(),
    )
    .await?;
    episode(&root, "D New", 1);
    let stopped = CancellationToken::new();
    let failure = stage_branches(
        &mut conn,
        &library,
        path_id,
        options(),
        &stopped,
        open().await?,
        |name| {
            assert_eq!(name, "A Changing");
            stopped.cancel();
        },
        None,
    )
    .await
    .err()
    .expect("interrupted bootstrap must fail");
    assert!(failure.to_string().contains("cancelled"));
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT branch_path FROM scan_checkpoints
        WHERE library_path_id=$1 AND branch_path<>'' AND relative_path='' ORDER BY branch_path",
    )
    .bind(path_id)
    .fetch_all(&mut *conn)
    .await?;
    assert_eq!(named, ["A Changing", "B Stable"]);
    let mut incomplete = Snapshot::default();
    incomplete
        .skipped
        .insert("B Stable/Season 01".into(), SkipReason::MissingName);
    assert!(hides_saved_paths(&mut conn, path_id, "B Stable", &incomplete).await?);
    assert!(!hides_saved_paths(&mut conn, other_path_id, "B Stable", &incomplete).await?);

    let mut visited = HashMap::<String, usize>::new();
    let mut order = Vec::new();
    let parent_stamp = fs::metadata(root.join("A Changing"))?.modified()?;
    let (_, snapshot) = stage_branches(
        &mut conn,
        &library,
        path_id,
        options(),
        &token,
        open().await?,
        |name| {
            *visited.entry(name.into()).or_default() += 1;
            order.push(name.to_owned());
            if name == "B Stable" {
                fs::remove_file(root.join(&first)).unwrap();
                episode(&root, "A Changing", 2);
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
        None,
    )
    .await?;
    assert_eq!(&order[..4], ["C Old", "D New", "A Changing", "B Stable"]);
    assert_eq!(visited["A Changing"], 2);
    assert_eq!(visited["B Stable"], 1);
    assert_eq!(visited["C Old"], 1);
    assert_eq!(visited["C Renamed"], 1);
    assert_eq!(visited["D New"], 1);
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
        "SELECT branch_fingerprint,xmin::text FROM scan_checkpoints
        WHERE library_path_id=$1 AND branch_path='B Stable' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(unchanged, stable.fingerprint);
    incomplete.skipped.clear();
    incomplete
        .skipped
        .insert("A Changing/Season 01".into(), SkipReason::CaseCollision);
    assert!(hides_saved_paths(&mut conn, path_id, "A Changing", &incomplete).await?);

    let mut count = 0;
    let mut stable_checks = 0;
    let outcome = stage_branches(
        &mut conn,
        &library,
        path_id,
        options(),
        &token,
        open().await?,
        |name| {
            if name == "B Stable" {
                stable_checks += 1;
            }
            if name == "A Changing" {
                count += 1;
                episode(&root, "A Changing", 10 + count as u16);
            }
        },
        None,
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
        "SELECT xmin::text FROM scan_checkpoints
        WHERE library_path_id=$1 AND branch_path='B Stable' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(stable_xmin, unchanged_xmin);

    let (publication, snapshot) = stage_branches(
        &mut conn,
        &library,
        path_id,
        options(),
        &token,
        open().await?,
        |_| {},
        None,
    )
    .await?;
    assert_eq!(snapshot.files.len(), 264 + MAX_ROUNDS);
    publication.finish(&token).await?;
    episode(&root, "A Changing", 52);
    assert!(
        publication
            .finish(&token)
            .await
            .unwrap_err()
            .to_string()
            .contains("changed before publication")
    );

    fs::rename(&root, scratch.path().join("Old root"))?;
    fs::create_dir(&root)?;
    let outcome = stage_branches(
        &mut conn,
        &library,
        path_id,
        options(),
        &token,
        open().await?,
        |_| {},
        None,
    )
    .await;
    assert!(
        outcome
            .err()
            .unwrap()
            .to_string()
            .contains("root identity changed")
    );
    let preserved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scan_checkpoints
        WHERE library_path_id=$1 AND branch_path<>'' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(preserved, 6);
    Ok(())
}
