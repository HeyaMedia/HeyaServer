use super::{inventory::facts, parse};
use anyhow::{Result, ensure};
use riverqueue::{Client, InsertOpts, JobArgs, JobState, UniqueOpts};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::collections::HashMap;
use uuid::Uuid;

pub const DEFAULT_LIMIT: u32 = 250;
pub const MAX_LIMIT: u32 = 1000;
#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "library_probe", unique(by_args))]
pub struct ProbeFiles {
    #[river(unique)]
    pub library_id: Uuid,
    pub limit: u32,
}

pub fn options() -> InsertOpts {
    InsertOpts::default()
        .with_queue("library_processing")
        .with_max_attempts(5)
        .with_unique(UniqueOpts::new().with_by_args(true).with_by_state([
            JobState::Available,
            JobState::Pending,
            JobState::Scheduled,
            JobState::Retryable,
            JobState::Running,
        ]))
}

pub async fn enqueue(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    library_id: Uuid,
    limit: u32,
) -> Result<i64> {
    validate_limit(limit)?;
    let client = Client::builder(pool.clone()).build()?;
    Ok(client
        .insert(ProbeFiles { library_id, limit })
        .opts(options())
        .tx(tx)
        .await?
        .id())
}

/// The sidecar hints beside these primary files. Paths are relative, so pass
/// files from one library path at a time.
pub async fn sidecars(conn: &mut PgConnection, primary_ids: &[Uuid]) -> Result<parse::Sidecars> {
    let ignored: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files f JOIN libraries_config c ON c.library_id=f.library_id
         AND c.library_path_id IS NULL AND c.key='use_local_data' AND c.value='false'
         WHERE f.id=$1)",
    )
    .bind(primary_ids.first())
    .fetch_one(&mut *conn)
    .await?;
    if ignored {
        return Ok(Default::default());
    }
    let assets: HashMap<_, _> = facts::associations(conn, primary_ids)
        .await?
        .into_iter()
        .filter(|asset| asset.hint_ready)
        .map(|asset| (asset.asset_id, parse::fold_name(&asset.path)))
        .collect();
    let asset_ids: Vec<_> = assets.keys().copied().collect();
    Ok(facts::load(conn, &asset_ids)
        .await?
        .into_iter()
        .filter_map(|(id, facts)| Some((assets.get(&id)?.clone(), parse::hints(facts.hints?))))
        .collect())
}

pub fn validate_limit(limit: u32) -> Result<()> {
    ensure!(
        (1..=MAX_LIMIT).contains(&limit),
        "probe limit must be between 1 and {MAX_LIMIT}"
    );
    Ok(())
}
