use std::{collections::HashMap, sync::Arc};

use anyhow::{Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use sqlx::{Connection, PgConnection, types::Json};
use tokio_util::sync::CancellationToken;

use super::{
    Library,
    inventory::{
        BootstrapRoot, BranchDigest, BranchProof, SkipReason, Snapshot, StagedFile, bootstrap_churn,
    },
};

pub(super) struct Options {
    pub(super) batch_size: usize,
    pub(super) restart: bool,
}

// The filesystem can return EAGAIN for minutes, then recover briefly.
// Check every 20 seconds after the initial retries. Bound the total sleep
// to an hour per batch and never hold a transaction across a retry.
fn reconnect_delays() -> impl Iterator<Item = u64> {
    [2, 8, 10].into_iter().chain(std::iter::repeat_n(20, 179))
}

pub(super) async fn reconnect<T, F: Future<Output = Result<T>>>(
    cancelled: &CancellationToken,
    mut read: impl FnMut() -> F,
) -> Result<T> {
    let mut waits = reconnect_delays().enumerate();
    loop {
        let error = match read().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let Some((retry, seconds)) = waits.next().filter(|_| super::smb::reconnecting(&error))
        else {
            return Err(error);
        };
        if retry == 0 || retry.is_multiple_of(15) {
            tracing::warn!(
                seconds,
                retry,
                "SMB share temporarily unavailable, retrying inventory"
            );
        }
        tokio::select! {
            _ = cancelled.cancelled() => anyhow::bail!("library scan cancelled"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(seconds)) => {}
        }
    }
}

const MAX_ROUNDS: usize = 4;
const PARALLEL_BRANCHES: usize = 4;
const CHUNK_FILES: usize = 256;

pub(super) struct Publication {
    root: Arc<BootstrapRoot>,
    confirmed: HashMap<String, Arc<BranchProof>>,
}

impl Publication {
    pub(super) async fn save_identity(&self, conn: &mut PgConnection, id: uuid::Uuid) -> Result<()> {
        use sha2::{Digest, Sha256};
        if sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_smb_proof') IS NOT NULL")
            .fetch_one(&mut *conn).await? {
            sqlx::query("INSERT INTO library_smb_proof(library_id,identity_hash) VALUES ($1,$2)
                ON CONFLICT(library_id) DO UPDATE SET identity_hash=excluded.identity_hash")
                .bind(id).bind(Sha256::digest(self.root.identity.as_bytes()).to_vec()).execute(conn).await?;
        }
        Ok(())
    }

    // Do not wait for a reconnect while the inventory transaction holds locks.
    pub(super) async fn commit_guard(&self) -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(3), self.root.clone().guard_generation())
            .await.map_err(|_| anyhow::anyhow!("library root unavailable"))?
    }

    pub(super) async fn finish(&self, cancelled: &CancellationToken) -> Result<()> {
        reconnect(cancelled, || self.root.clone().finish()).await?;
        let names = self.root.names()?;
        let valid = validate_branches(&self.root, &names, &self.confirmed, cancelled).await?;
        ensure!(
            valid.len() == names.len(),
            "library changed during scan. A confirmed SMB subtree changed before publication; verified branches saved"
        );
        reconnect(cancelled, || self.root.clone().finish()).await
    }
}

pub(super) async fn require_empty(conn: &mut PgConnection, library: uuid::Uuid) -> Result<()> {
    let has_inventory: bool = sqlx::query_scalar(
        "SELECT scanned_at IS NOT NULL OR EXISTS (SELECT FROM library_file WHERE library_id=$1)
         FROM library WHERE id=$1",
    )
    .bind(library)
    .fetch_one(conn)
    .await?;
    ensure!(
        !has_inventory,
        "batched inventory is only available before the first successful scan"
    );
    Ok(())
}

pub(super) async fn stage(
    conn: &mut PgConnection,
    library: &Library,
    run_id: i64,
    options: Options,
    cancelled: &CancellationToken,
    progressive: Option<&mut super::scan::Progressive<'_>>,
) -> Result<(Publication, Snapshot)> {
    ensure!((1..=10_000).contains(&options.batch_size), "invalid checkpoint size");
    let root = read_view(cancelled, || BootstrapRoot::open(library)).await?;
    stage_branches(conn, library, run_id, options, cancelled, root, |_| {}, progressive).await
}

#[cfg(test)]
async fn stage_from(
    conn: &mut PgConnection,
    library: &Library,
    run_id: i64,
    options: Options,
    cancelled: &CancellationToken,
    root: BootstrapRoot,
    checkpointed: impl FnMut(&str) + Send,
) -> Result<(Publication, Snapshot)> {
    stage_branches(conn, library, run_id, options, cancelled, root, checkpointed, None).await
}

async fn stage_branches(
    conn: &mut PgConnection,
    library: &Library,
    run_id: i64,
    options: Options,
    cancelled: &CancellationToken,
    root: BootstrapRoot,
    mut checkpointed: impl FnMut(&str) + Send,
    mut progressive: Option<&mut super::scan::Progressive<'_>>,
) -> Result<(Publication, Snapshot)> {
    let mut tx = conn.begin().await?;
    if options.restart {
        sqlx::query("DELETE FROM library_bootstrap WHERE library_id=$1")
            .bind(library.id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO library_bootstrap(library_id,root_stamp,root_identity) VALUES($1,$2,$3)
         ON CONFLICT(library_id) DO UPDATE SET root_identity=excluded.root_identity
         WHERE library_bootstrap.root_identity IS NULL AND library_bootstrap.root_stamp=excluded.root_stamp",
    )
    .bind(library.id)
    .bind(&root.manifest)
    .bind(&root.identity)
    .execute(&mut *tx)
    .await?;
    let identity: String =
        sqlx::query_scalar("SELECT coalesce(root_identity,'') FROM library_bootstrap WHERE library_id=$1")
            .bind(library.id)
            .fetch_one(&mut *tx)
            .await?;
    ensure!(
        identity == root.identity,
        "library changed during scan. The SMB bootstrap root identity changed; confirm the root before using --restart-bootstrap"
    );
    if progressive.is_some() && sqlx::query_scalar::<_, bool>("SELECT to_regclass('library_smb_proof') IS NOT NULL")
        .fetch_one(&mut *tx).await?
    {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(root.identity.as_bytes()).to_vec();
        sqlx::query("INSERT INTO library_smb_proof(library_id,identity_hash) VALUES ($1,$2) ON CONFLICT(library_id) DO NOTHING")
            .bind(library.id).bind(&hash).execute(&mut *tx).await?;
        let expected: Vec<u8> = sqlx::query_scalar("SELECT identity_hash FROM library_smb_proof WHERE library_id=$1")
            .bind(library.id).fetch_one(&mut *tx).await?;
        if expected != hash {
            // Require the normal full verification if the saved proof differs.
            progressive = None;
        }
    }
    tx.commit().await?;

    let mut saved: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT name,fingerprint FROM library_bootstrap_branch WHERE library_id=$1",
    )
    .bind(library.id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let legacy = if root.names()?.iter().all(|name| saved.contains_key(name)) {
        HashMap::new()
    } else {
        legacy_fingerprints(conn, library, &saved, cancelled).await?
    };
    let mut confirmed = HashMap::<String, Arc<BranchProof>>::new();
    let mut root = Arc::new(root);

    for round in 1..=MAX_ROUNDS {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        let names = root.names()?;
        let mut pending: Vec<_> = names
            .iter()
            .enumerate()
            .filter(|(_, name)| !confirmed.contains_key(*name))
            .collect();
        // Another interruption should still be able to extend the checkpoint.
        pending.sort_by_key(|(_, name)| saved.contains_key(*name) || legacy.contains_key(*name));
        report_progress(conn, run_id, names.len() - pending.len(), names.len()).await?;

        // Limit outstanding branch snapshots even when the configured checkpoint
        // window is large. An unstable branch cannot roll back its neighbors.
        for window in pending.chunks(options.batch_size) {
            for group in window.chunks(PARALLEL_BRANCHES) {
                reconnect(cancelled, || root.clone().check_mount()).await?;
                let jobs: Vec<_> = group
                    .iter()
                    .map(|(at, name)| {
                        let at = *at;
                        let root = root.clone();
                        let expected = saved.get(*name).or_else(|| legacy.get(*name)).cloned();
                        let name = (*name).clone();
                        async move {
                            let branch = reconnect(cancelled, || {
                                root.clone().observe_branch(at, expected.clone(), cancelled)
                            })
                            .await;
                            (name, branch)
                        }
                    })
                    .collect();
                let observations: Vec<_> = stream::iter(jobs)
                    .buffered(PARALLEL_BRANCHES)
                    .collect()
                    .await;
                reconnect(cancelled, || root.clone().check_mount()).await?;

                let mut fatal = None;
                for (name, branch) in observations {
                    ensure!(!cancelled.is_cancelled(), "library scan cancelled");
                    let branch = match branch {
                        Ok(branch) => branch,
                        Err(error) if bootstrap_churn(&error) => continue,
                        Err(error) => {
                            fatal.get_or_insert(error);
                            continue;
                        }
                    };
                    if saved.get(&name) != Some(&branch.fingerprint) {
                        if hides_saved_paths(
                            conn,
                            library.id,
                            &name,
                            &branch.snapshot,
                            saved.contains_key(&name),
                        )
                        .await?
                        {
                            // A name still in a directory listing could not be
                            // resolved. Preserve the prior complete branch.
                            continue;
                        }
                        save_branch(
                            conn,
                            library.id,
                            &identity,
                            &name,
                            &branch.fingerprint,
                            &branch.snapshot,
                        )
                        .await?;
                        saved.insert(name.clone(), branch.fingerprint);
                    }
                    if let Some(progressive) = progressive.as_deref_mut() {
                        let mut companions = super::companions::Index::default();
                        for file in &branch.snapshot.files {
                            companions.insert(&file.path, &file.stamp, file.class, file.asset);
                        }
                        progressive.write(conn, library, &branch.snapshot.files, &companions, Some(&root)).await?;
                    }
                    checkpointed(&name);
                    confirmed.insert(name, Arc::new(branch.proof));
                }
                report_progress(conn, run_id, confirmed.len(), names.len()).await?;
                if let Some(error) = fatal {
                    return Err(error);
                }
            }
            tracing::info!(library_id=%library.id, completed=confirmed.len(), total=names.len(), round,
                "saved SMB inventory branches");
        }

        // Reobserve the root and check namespace generations for every confirmed
        // branch. Child-directory stamps catch nested changes that do not alter
        // the top-level directory or root timestamps.
        let current = Arc::new(read_view(cancelled, || root.refresh()).await?);
        let current_names = current.names()?;
        let valid = validate_branches(&current, &current_names, &confirmed, cancelled).await?;
        confirmed.retain(|name, _| valid.contains(name));
        let next = Arc::new(read_view(cancelled, || current.refresh()).await?);

        if next.manifest == current.manifest && confirmed.len() == current_names.len() {
            let snapshot = load_snapshot(conn, library, &current_names, cancelled).await?;
            match reconnect(cancelled, || next.clone().finish()).await {
                Ok(()) => {
                    return Ok((
                        Publication {
                            root: next,
                            confirmed,
                        },
                        snapshot,
                    ));
                }
                Err(error) if bootstrap_churn(&error) && !cancelled.is_cancelled() => {
                    root = next;
                }
                Err(error) => return Err(error),
            }
        } else {
            root = next;
        }
    }

    anyhow::bail!(
        "library changed during scan. SMB bootstrap did not settle after {MAX_ROUNDS} passes; verified branches saved, rerun the same command"
    )
}

async fn read_view<F: Future<Output = Result<BootstrapRoot>>>(
    cancelled: &CancellationToken,
    mut read: impl FnMut() -> F,
) -> Result<BootstrapRoot> {
    // A directory can change even while its root listing is being read.
    for _ in 1..MAX_ROUNDS {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        match reconnect(cancelled, &mut read).await {
            Err(error) if bootstrap_churn(&error) => continue,
            result => return result,
        }
    }
    reconnect(cancelled, &mut read).await
}

async fn report_progress(
    conn: &mut PgConnection,
    id: i64,
    done: usize,
    total: usize,
) -> Result<()> {
    sqlx::query("UPDATE scan_run SET processed=$2,total=$3 WHERE id=$1")
        .bind(id)
        .bind(done as i64)
        .bind(total as i64)
        .execute(conn)
        .await?;
    Ok(())
}

async fn validate_branches(
    root: &Arc<BootstrapRoot>,
    names: &[String],
    confirmed: &HashMap<String, Arc<BranchProof>>,
    cancelled: &CancellationToken,
) -> Result<std::collections::HashSet<String>> {
    let jobs: Vec<_> = names
        .iter()
        .enumerate()
        .filter_map(|(at, name)| Some((at, name.clone(), confirmed.get(name)?.clone())))
        .map(|(at, name, proof)| {
            let root = root.clone();
            async move {
                match reconnect(cancelled, || {
                    root.clone().validate_branch(at, proof.clone(), cancelled)
                })
                .await
                {
                    Ok(true) => Ok(Some(name)),
                    Ok(false) => Ok(None),
                    Err(error) if bootstrap_churn(&error) => Ok(None),
                    Err(error) => Err(error),
                }
            }
        })
        .collect();
    let mut matches = stream::iter(jobs).buffer_unordered(PARALLEL_BRANCHES);
    let mut valid = std::collections::HashSet::new();
    while let Some(name) = matches.try_next().await? {
        valid.extend(name);
    }
    reconnect(cancelled, || root.clone().check_mount()).await?;
    Ok(valid)
}

fn top_name(path: &str) -> &str {
    path.split('/').next().unwrap_or_default()
}

type Chunk = (Json<Vec<StagedFile>>, Json<HashMap<String, SkipReason>>);

async fn legacy_fingerprints(
    conn: &mut PgConnection,
    library: &Library,
    saved: &HashMap<String, String>,
    cancelled: &CancellationToken,
) -> Result<HashMap<String, String>> {
    let mut rows = sqlx::query_as::<_, Chunk>(
        "SELECT files,skipped FROM library_bootstrap_chunk WHERE library_id=$1
         ORDER BY batch_start,chunk_index",
    )
    .bind(library.id)
    .fetch(conn);
    let mut digests: HashMap<String, BranchDigest> = HashMap::new();
    while let Some((Json(files), Json(skipped))) = rows.try_next().await? {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        for file in files {
            let file = file.restore(library)?;
            let name = top_name(&file.path);
            if !saved.contains_key(name) {
                digests.entry(name.to_owned()).or_default().file(&file);
            }
        }
        for (path, reason) in skipped {
            let name = top_name(&path);
            if !saved.contains_key(name) {
                digests
                    .entry(name.to_owned())
                    .or_default()
                    .skipped(path, reason);
            }
        }
    }
    // A legacy ordinal or an empty legacy chunk cannot prove a name absent.
    // These are comparison hints only. Every branch is observed again.
    Ok(digests
        .into_iter()
        .map(|(name, digest)| (name, digest.finish()))
        .collect())
}

async fn hides_saved_paths(
    conn: &mut PgConnection,
    library: uuid::Uuid,
    name: &str,
    observed: &Snapshot,
    saved: bool,
) -> Result<bool> {
    if observed.skipped.is_empty() {
        return Ok(false);
    }
    let hidden: Vec<_> = observed.skipped.keys().cloned().collect();
    let hidden_by_skip: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT FROM (
                 SELECT files FROM library_bootstrap_branch_chunk WHERE $4 AND library_id=$1 AND name=$2
                 UNION ALL
                 SELECT files FROM library_bootstrap_chunk WHERE NOT $4 AND library_id=$1
             ) c CROSS JOIN LATERAL jsonb_array_elements(c.files) AS f
             WHERE EXISTS(SELECT FROM unnest($3::text[]) AS p(prefix)
                 WHERE f->>'path'=p.prefix OR starts_with(f->>'path',p.prefix||'/'))
         )",
    ).bind(library).bind(name).bind(hidden).bind(saved).fetch_one(conn).await?;
    Ok(hidden_by_skip)
}

async fn save_branch(
    conn: &mut PgConnection,
    library: uuid::Uuid,
    identity: &str,
    name: &str,
    fingerprint: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let mut tx = conn.begin().await?;
    let unchanged: bool = sqlx::query_scalar(
        "SELECT root_identity IS NOT DISTINCT FROM $2 FROM library_bootstrap WHERE library_id=$1 FOR UPDATE",
    ).bind(library).bind(identity).fetch_one(&mut *tx).await?;
    ensure!(unchanged, "SMB inventory checkpoint changed");
    sqlx::query(
        "INSERT INTO library_bootstrap_branch AS b(library_id,name,fingerprint) VALUES($1,$2,$3)
         ON CONFLICT(library_id,name) DO UPDATE SET fingerprint=excluded.fingerprint",
    )
    .bind(library)
    .bind(name)
    .bind(fingerprint)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM library_bootstrap_branch_chunk WHERE library_id=$1 AND name=$2")
        .bind(library)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    let parts = snapshot.files.len().div_ceil(CHUNK_FILES).max(1);
    for part in 0..parts {
        let start = part * CHUNK_FILES;
        let files: Vec<_> = snapshot.files[start..(start + CHUNK_FILES).min(snapshot.files.len())]
            .iter()
            .map(StagedFile::stage)
            .collect();
        sqlx::query(
            "INSERT INTO library_bootstrap_branch_chunk(library_id,name,chunk_index,files,skipped)
             VALUES($1,$2,$3,$4,coalesce($5,'{}'::jsonb))",
        )
        .bind(library)
        .bind(name)
        .bind(part as i32)
        .bind(Json(files))
        .bind((part == 0).then_some(Json(&snapshot.skipped)))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn load_snapshot(
    conn: &mut PgConnection,
    library: &Library,
    names: &[String],
    cancelled: &CancellationToken,
) -> Result<Snapshot> {
    let mut rows = sqlx::query_as::<
        _,
        (
            String,
            Json<Vec<StagedFile>>,
            Json<HashMap<String, SkipReason>>,
        ),
    >(
        "SELECT name,files,skipped FROM library_bootstrap_branch_chunk
         WHERE library_id=$1 AND name=ANY($2) ORDER BY name COLLATE \"C\",chunk_index",
    )
    .bind(library.id)
    .bind(names)
    .fetch(conn);
    let mut snapshot = Snapshot::default();
    let mut loaded = std::collections::HashSet::new();
    while let Some((name, Json(files), Json(skipped))) = rows.try_next().await? {
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        for file in files {
            let file = file.restore(library)?;
            ensure!(
                top_name(&file.path) == name,
                "invalid staged SMB branch path"
            );
            snapshot.files.push(file);
        }
        for (path, reason) in skipped {
            ensure!(top_name(&path) == name, "invalid skipped SMB branch path");
            snapshot.skipped.insert(path, reason);
        }
        loaded.insert(name);
    }
    ensure!(
        loaded.len() == names.len(),
        "SMB inventory checkpoint is incomplete"
    );
    Ok(snapshot)
}
#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use std::io::{Error, ErrorKind};
    #[test]
    fn temporary_outages_have_a_finite_wait_and_short_retry_interval() {
        assert_eq!(reconnect_delays().sum::<u64>(), 3600);
        assert!(reconnect_delays().all(|seconds| (1..=20).contains(&seconds)));
    }

    #[tokio::test]
    async fn only_retry_temporary_outages_and_allow_cancellation() {
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::PermissionDenied,
            ErrorKind::NotFound,
        ] {
            let result = reconnect(&cancelled, || async {
                Err::<(), _>(Error::from(kind)).context("read remote directory")
            })
            .await
            .unwrap_err();
            assert_eq!(
                result.to_string() == "library scan cancelled",
                kind == ErrorKind::WouldBlock
            );
        }
    }
}

#[cfg(test)]
mod resume_tests;
