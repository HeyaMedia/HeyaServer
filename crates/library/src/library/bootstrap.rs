use std::{collections::HashMap, time::Duration};

use anyhow::{Result, ensure};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    inventory::{BootstrapRoot, SkipReason, Snapshot, bootstrap_churn, modified_at},
    volume,
};

pub(super) struct Options {
    pub(super) batch_size: usize,
    pub(super) restart: bool,
}

pub(super) fn reconnect_delays() -> impl Iterator<Item = u64> {
    [2, 8, 10].into_iter().chain(std::iter::repeat_n(20, 179))
}

pub(super) async fn reconnect<T, F: Future<Output = Result<T>>>(
    cancelled: &CancellationToken,
    mut read: impl FnMut() -> F,
) -> Result<T> {
    let mut waits = reconnect_delays().enumerate();
    loop {
        let result = tokio::select! {
            biased;
            _ = cancelled.cancelled() => anyhow::bail!("library scan cancelled"),
            result = read() => result,
        };
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some((retry, seconds)) = waits.next().filter(|_| volume::unreachable(&error)) else {
            return Err(error);
        };
        if retry == 0 || retry.is_multiple_of(15) {
            tracing::warn!(target: "heya::library::bootstrap",
                seconds,
                retry,
                "library storage temporarily unavailable, retrying inventory"
            );
        }
        tokio::select! {
            _ = cancelled.cancelled() => anyhow::bail!("library scan cancelled"),
            _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
        }
    }
}

const MAX_ROUNDS: usize = 4;
const CHUNK_FILES: usize = 256;

fn digest(value: &str) -> String {
    use sha2::{Digest, Sha256};

    hex::encode(Sha256::digest(value.as_bytes()))
}

/// The saved proof of a root. A share and its proven local folder are the same
/// root, and a scan can go on from one with the other.
fn root_proof(identity: &str) -> String {
    identity
        .strip_prefix(super::volume::PROVEN)
        .map_or_else(|| digest(identity), str::to_owned)
}

/// Check the root against the saved proof and read the saved fingerprints.
pub(super) async fn begin(
    conn: &mut PgConnection,
    path_id: Uuid,
    root_identity: &str,
    restart: bool,
) -> Result<HashMap<String, String>> {
    super::inventory::check_root_identity(conn, path_id, root_identity).await?;
    let identity = root_proof(root_identity);
    let mut tx = crate::db::begin_found(conn).await?;
    if restart {
        sqlx::query("DELETE FROM scan_checkpoints WHERE library_path_id=$1")
            .bind(path_id)
            .execute(&mut *tx)
            .await?;
    }
    // The empty branch is the root proof. Real top-level names are nonempty.
    sqlx::query("INSERT INTO scan_checkpoints (library_path_id,branch_path,relative_path,branch_fingerprint)
        VALUES($1,'','',$2) ON CONFLICT DO NOTHING")
        .bind(path_id).bind(&identity).execute(&mut *tx).await?;
    let expected: String = sqlx::query_scalar(
        "SELECT branch_fingerprint FROM scan_checkpoints
        WHERE library_path_id=$1 AND branch_path='' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(
        // 0.1.10 saved a proven folder in the second form.
        expected == identity || expected == digest(&format!("{}{identity}", super::volume::PROVEN)),
        "library changed during scan. The bootstrap root identity changed; confirm the root before using --restart-bootstrap"
    );
    tx.commit().await?;

    Ok(sqlx::query_as::<_, (String, String)>(
        "SELECT branch_path,branch_fingerprint FROM scan_checkpoints
         WHERE library_path_id=$1 AND branch_path<>'' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect())
}

pub(super) async fn read_view<F: Future<Output = Result<BootstrapRoot>>>(
    cancelled: &CancellationToken,
    mut read: impl FnMut() -> F,
) -> Result<BootstrapRoot> {
    for _ in 1..MAX_ROUNDS {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        match reconnect(cancelled, &mut read).await {
            Err(error) if bootstrap_churn(&error) => continue,
            result => return result,
        }
    }
    reconnect(cancelled, &mut read).await
}

pub(super) async fn hides_saved_paths(
    conn: &mut PgConnection,
    path_id: Uuid,
    name: &str,
    observed: &Snapshot,
) -> Result<bool> {
    // What did not open is left as saved and does not hold back the rest.
    let hidden: Vec<_> = observed
        .skipped
        .iter()
        .filter(|&(_, &reason)| reason != SkipReason::Unopenable)
        .map(|(path, _)| path)
        .collect();
    if hidden.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar("SELECT EXISTS(
        SELECT FROM scan_checkpoints c WHERE c.library_path_id=$1 AND c.branch_path=$2 AND c.size_bytes IS NOT NULL
          AND EXISTS(SELECT FROM unnest($3::text[]) AS p(prefix)
              WHERE c.relative_path=p.prefix OR starts_with(c.relative_path,p.prefix||'/')))")
        .bind(path_id).bind(name).bind(hidden).fetch_one(conn).await?)
}

pub(super) async fn save_branch(
    conn: &mut PgConnection,
    path_id: Uuid,
    name: &str,
    fingerprint: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let mut tx = crate::db::begin_found(conn).await?;
    sqlx::query("DELETE FROM scan_checkpoints WHERE library_path_id=$1 AND branch_path=$2")
        .bind(path_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO scan_checkpoints (library_path_id,branch_path,relative_path,branch_fingerprint)
        VALUES($1,$2,'',$3)")
        .bind(path_id).bind(name).bind(fingerprint).execute(&mut *tx).await?;
    for chunk in snapshot.files.chunks(CHUNK_FILES) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO scan_checkpoints
            (library_path_id,branch_path,relative_path,size_bytes,modified_at,content_stamp) ",
        );
        query.push_values(chunk, |mut row, file| {
            row.push_bind(path_id)
                .push_bind(name)
                .push_bind(&file.path)
                .push_bind(file.size_bytes)
                .push_bind(modified_at(file.modified_ns))
                .push_bind(&file.stamp);
        });
        query.build().execute(&mut *tx).await?;
    }
    let skipped: Vec<_> = snapshot.skipped.iter().collect();
    for chunk in skipped.chunks(CHUNK_FILES) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO scan_checkpoints
            (library_path_id,branch_path,relative_path,skip_reason) ",
        );
        query.push_values(chunk, |mut row, (name_path, reason)| {
            let code = match reason {
                SkipReason::MissingName => "missing_name",
                SkipReason::CaseCollision => "case_collision",
                SkipReason::Unopenable => "unopenable",
            };
            row.push_bind(path_id)
                .push_bind(name)
                .push_bind(*name_path)
                .push_bind(code);
        });
        query.build().execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use std::io::{Error, ErrorKind};

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_scan_goes_on_when_its_folder_was_proven_meanwhile() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("scan_proof_test").await;
        crate::db::migrate(&pool).await?;
        let mut conn = pool.acquire().await?;
        let (library, path) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO libraries(id,name,kind) VALUES($1,'shows','tv')")
            .bind(library)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "INSERT INTO library_paths(id,library_id,path) VALUES($1,$2,'smb://nas/shows')",
        )
        .bind(path)
        .bind(library)
        .execute(&mut *conn)
        .await?;
        let share = "smb://nas/shows:7";
        crate::library::inventory::save_root_identity(&mut conn, library, path, share).await?;
        let proven = format!("{}{}", super::super::volume::PROVEN, digest(share));
        // The scan stopped with the share and goes on with the disk, and back.
        for identity in [share, &proven, share] {
            begin(&mut conn, path, identity, false).await?;
        }
        // What 0.1.10 left behind.
        sqlx::query("UPDATE scan_checkpoints SET branch_fingerprint=$1")
            .bind(digest(&proven))
            .execute(&mut *conn)
            .await?;
        for identity in [share, &proven] {
            begin(&mut conn, path, identity, false).await?;
        }
        assert!(
            begin(&mut conn, path, "smb://nas/other:9", false)
                .await
                .is_err()
        );
        sqlx::query("DELETE FROM libraries_config")
            .execute(&mut *conn)
            .await?;
        assert!(
            begin(&mut conn, path, "smb://nas/other:9", false)
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn temporary_outages_have_a_finite_wait_and_short_retry_interval() {
        assert_eq!(reconnect_delays().sum::<u64>(), 3600);
        assert!(reconnect_delays().all(|seconds| (1..=20).contains(&seconds)));
    }

    #[tokio::test]
    async fn only_retry_temporary_outages_and_allow_cancellation() {
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::PermissionDenied,
            ErrorKind::NotFound,
        ] {
            // Cancel during the read, so only a retry can notice it.
            let cancelled = CancellationToken::new();
            let result = reconnect(&cancelled, || async {
                cancelled.cancel();
                Err::<(), _>(Error::from(kind)).context("read remote directory")
            })
            .await;
            assert_eq!(
                result.unwrap_err().to_string() == "library scan cancelled",
                kind == ErrorKind::WouldBlock
            );
        }
    }
}
