use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    Library,
    inventory::{BootstrapRoot, BranchProof, SkipReason, Snapshot, bootstrap_churn, modified_at},
    progress::{self, Phase, Progress, Task, Unit},
    volume::{self, Volume},
};

pub(super) struct Options {
    pub(super) batch_size: usize,
    pub(super) restart: bool,
}

fn reconnect_delays() -> impl Iterator<Item = u64> {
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
            tracing::warn!(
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
const PARALLEL_BRANCHES: usize = 4;
const CHUNK_FILES: usize = 256;

struct Confirmed {
    proof: Arc<BranchProof>,
    snapshot: Snapshot,
}

pub(super) struct Publication {
    root: Arc<BootstrapRoot>,
    confirmed: HashMap<String, Confirmed>,
}

impl Publication {
    pub(super) fn identity(&self) -> &str {
        &self.root.identity
    }

    pub(super) async fn commit_guard(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(3), self.root.clone().guard_generation())
            .await
            .map_err(|_| anyhow::anyhow!("library root unavailable"))?
    }

    pub(super) async fn finish(&self, cancelled: &CancellationToken) -> Result<()> {
        reconnect(cancelled, || self.root.clone().finish()).await?;
        let names = self.root.names()?;
        let valid = validate_branches(&self.root, &names, &self.confirmed, cancelled).await?;
        ensure!(
            valid.len() == names.len(),
            "library changed during scan. A confirmed subtree changed before publication; verified branches saved"
        );
        reconnect(cancelled, || self.root.clone().finish()).await
    }
}

pub(super) async fn stage(
    conn: &mut PgConnection,
    library: &Library,
    path_id: Uuid,
    volume: &Volume,
    options: Options,
    cancelled: &CancellationToken,
    progressive: Option<&mut super::scan::Progressive<'_>>,
) -> Result<(Publication, Snapshot)> {
    ensure!(
        (1..=10_000).contains(&options.batch_size),
        "invalid checkpoint size"
    );
    let root = read_view(cancelled, || BootstrapRoot::open(volume, library.kind)).await?;
    stage_branches(
        conn,
        library,
        path_id,
        options,
        cancelled,
        root,
        |_| {},
        progressive,
    )
    .await
}

async fn stage_branches(
    conn: &mut PgConnection,
    library: &Library,
    path_id: Uuid,
    options: Options,
    cancelled: &CancellationToken,
    root: BootstrapRoot,
    mut checkpointed: impl FnMut(&str) + Send,
    mut progressive: Option<&mut super::scan::Progressive<'_>>,
) -> Result<(Publication, Snapshot)> {
    use sha2::{Digest, Sha256};

    super::inventory::check_root_identity(conn, path_id, &root.identity).await?;
    let identity = hex::encode(Sha256::digest(root.identity.as_bytes()));
    let mut tx = conn.begin().await?;
    if options.restart {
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
        expected == identity,
        "library changed during scan. The bootstrap root identity changed; confirm the root before using --restart-bootstrap"
    );
    tx.commit().await?;

    let mut saved: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT branch_path,branch_fingerprint FROM scan_checkpoints
         WHERE library_path_id=$1 AND branch_path<>'' AND relative_path=''",
    )
    .bind(path_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let mut confirmed = HashMap::<String, Confirmed>::new();
    let mut root = Arc::new(root);
    for round in 1..=MAX_ROUNDS {
        let mut files = confirmed
            .values()
            .map(|branch| branch.snapshot.files.len())
            .sum::<usize>();
        ensure!(!cancelled.is_cancelled(), "library scan cancelled");
        let names = root.names()?;
        let mut pending: Vec<_> = names
            .iter()
            .enumerate()
            .filter(|(_, name)| !confirmed.contains_key(*name))
            .collect();
        pending.sort_by_key(|(_, name)| saved.contains_key(*name));
        for window in pending.chunks(options.batch_size) {
            for group in window.chunks(PARALLEL_BRANCHES) {
                progress::report(
                    &mut *conn,
                    Progress::new(Task::LibraryScan, Some(library.id), Phase::Listing)
                        .named(group[0].1, None)
                        .count(confirmed.len(), names.len(), Unit::Folders)
                        .found(files),
                )
                .await;
                reconnect(cancelled, || root.clone().confirm()).await?;
                let jobs: Vec<_> = group
                    .iter()
                    .map(|(at, name)| {
                        let at = *at;
                        let root = root.clone();
                        let expected = saved.get(*name).cloned();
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
                reconnect(cancelled, || root.clone().confirm()).await?;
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
                        if hides_saved_paths(conn, path_id, &name, &branch.snapshot).await? {
                            continue;
                        }
                        save_branch(conn, path_id, &name, &branch.fingerprint, &branch.snapshot)
                            .await?;
                        saved.insert(name.clone(), branch.fingerprint);
                    }
                    if let Some(progressive) = progressive.as_deref_mut() {
                        let mut companions = super::companions::Index::default();
                        for file in &branch.snapshot.files {
                            companions.insert(&file.path, &file.stamp, file.class, file.asset);
                        }
                        progressive
                            .write(
                                conn,
                                library,
                                &branch.snapshot.files,
                                &companions,
                                Some(&root),
                            )
                            .await?;
                    }
                    checkpointed(&name);
                    files += branch.snapshot.files.len();
                    progress::report(
                        &mut *conn,
                        Progress::new(Task::LibraryScan, Some(library.id), Phase::Listing)
                            .named(&name, None)
                            .count(confirmed.len() + 1, names.len(), Unit::Folders)
                            .found(files),
                    )
                    .await;
                    confirmed.insert(
                        name,
                        Confirmed {
                            proof: Arc::new(branch.proof),
                            snapshot: branch.snapshot,
                        },
                    );
                }
                if let Some(error) = fatal {
                    return Err(error);
                }
            }
            tracing::info!(library_id=%library.id,%path_id,completed=confirmed.len(),total=names.len(),round,"saved inventory branches");
        }
        let current = Arc::new(read_view(cancelled, || root.refresh()).await?);
        let current_names = current.names()?;
        let valid = validate_branches(&current, &current_names, &confirmed, cancelled).await?;
        confirmed.retain(|name, _| valid.contains(name));
        let next = Arc::new(read_view(cancelled, || current.refresh()).await?);
        if next.manifest == current.manifest && confirmed.len() == current_names.len() {
            match reconnect(cancelled, || next.clone().finish()).await {
                Ok(()) => {
                    let mut snapshot = Snapshot::default();
                    // Each saved branch was reobserved, which preserves the
                    // exact directory-entry identities and nanosecond stamps.
                    for name in current_names {
                        let branch =
                            &mut confirmed.get_mut(&name).expect("validated branch").snapshot;
                        snapshot.files.append(&mut branch.files);
                        snapshot.skipped.extend(branch.skipped.drain());
                    }
                    return Ok((
                        Publication {
                            root: next,
                            confirmed,
                        },
                        snapshot,
                    ));
                }
                Err(error) if bootstrap_churn(&error) && !cancelled.is_cancelled() => (),
                Err(error) => return Err(error),
            }
        }
        root = next;
    }
    anyhow::bail!(
        "library changed during scan. The bootstrap did not settle after {MAX_ROUNDS} passes; verified branches saved, rerun the same command"
    )
}

async fn read_view<F: Future<Output = Result<BootstrapRoot>>>(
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

async fn validate_branches(
    root: &Arc<BootstrapRoot>,
    names: &[String],
    confirmed: &HashMap<String, Confirmed>,
    cancelled: &CancellationToken,
) -> Result<HashSet<String>> {
    let jobs: Vec<_> = names
        .iter()
        .enumerate()
        .filter_map(|(at, name)| {
            let proof = confirmed.get(name)?.proof.clone();
            Some(async move {
                match reconnect(cancelled, || {
                    root.clone().validate_branch(at, proof.clone(), cancelled)
                })
                .await
                {
                    Ok(true) => Ok(Some(name.clone())),
                    Ok(false) => Ok(None),
                    Err(error) if bootstrap_churn(&error) => Ok(None),
                    Err(error) => Err(error),
                }
            })
        })
        .collect();
    let mut matches = stream::iter(jobs).buffer_unordered(PARALLEL_BRANCHES);
    let mut valid = HashSet::new();
    while let Some(name) = matches.try_next().await? {
        valid.extend(name);
    }
    reconnect(cancelled, || root.clone().confirm()).await?;
    Ok(valid)
}

async fn hides_saved_paths(
    conn: &mut PgConnection,
    path_id: Uuid,
    name: &str,
    observed: &Snapshot,
) -> Result<bool> {
    if observed.skipped.is_empty() {
        return Ok(false);
    }
    let hidden: Vec<_> = observed.skipped.keys().collect();
    Ok(sqlx::query_scalar("SELECT EXISTS(
        SELECT FROM scan_checkpoints c WHERE c.library_path_id=$1 AND c.branch_path=$2 AND c.size_bytes IS NOT NULL
          AND EXISTS(SELECT FROM unnest($3::text[]) AS p(prefix)
              WHERE c.relative_path=p.prefix OR starts_with(c.relative_path,p.prefix||'/')))")
        .bind(path_id).bind(name).bind(hidden).fetch_one(conn).await?)
}

async fn save_branch(
    conn: &mut PgConnection,
    path_id: Uuid,
    name: &str,
    fingerprint: &str,
    snapshot: &Snapshot,
) -> Result<()> {
    let mut tx = conn.begin().await?;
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

#[cfg(test)]
mod resume_tests;
