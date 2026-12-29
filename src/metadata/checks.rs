//! What the background checks have done, in the check rows in `steps`. A pass over a
//! whole library takes hours, so a restart must go on where the last run ended.
//! A job's name ends in a number that counts up when its rules change.

use sqlx::PgPool;
use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// The items of a pass that are still to do. The statement that finds them
/// reads a whole library, so it does not run again at every round.
pub struct Due<T> {
    pub left: VecDeque<T>,
    read: Option<Instant>,
}

/// How long after reading them the items are read again. That reads every
/// song's match, and these checks only tidy up behind the matching.
const REREAD: Duration = Duration::from_secs(3600);

impl<T> Default for Due<T> {
    fn default() -> Self {
        Self {
            left: VecDeque::new(),
            read: None,
        }
    }
}

impl<T> Due<T> {
    /// Whether all are done and it is time to look for new ones.
    pub fn stale(&self) -> bool {
        self.left.is_empty() && self.read.is_none_or(|at| at.elapsed() >= REREAD)
    }

    pub fn fill(&mut self, items: impl IntoIterator<Item = T>) {
        self.left = items.into_iter().collect();
        self.read = Some(Instant::now());
    }
}

/// Changes when the facts that a check reads change.
pub fn stamp(facts: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    facts.hash(&mut hasher);
    hasher.finish()
}

/// The items that are not due yet, with their state and the time left.
pub async fn load(pool: &PgPool, job: &str) -> sqlx::Result<HashMap<Uuid, (String, Duration)>> {
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT entity_id,input_state,ceil(extract(epoch FROM due_at-now()))::bigint
         FROM steps WHERE family='check' AND step=$1 AND due_at>now()",
    )
    .bind(job)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, state, left)| (id, (state, Duration::from_secs(left.max(0) as u64))))
        .collect())
}

/// The item that a job checked last, for a pass that goes through all in order.
pub async fn last(pool: &PgPool, job: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT entity_id FROM steps WHERE family='check' AND step=$1
         ORDER BY due_at-make_interval(secs=>waited) DESC,entity_id DESC LIMIT 1",
    )
    .bind(job)
    .fetch_optional(pool)
    .await
}

/// Remember these items and their states. They are due again after `wait`. An
/// item that is gone is left out.
pub async fn save(
    pool: &PgPool,
    job: &str,
    items: &[(Uuid, String)],
    wait: Duration,
) -> sqlx::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    // One row for each item, the newest.
    let items: HashMap<Uuid, &str> = items.iter().map(|(id, s)| (*id, s.as_str())).collect();
    let (ids, states): (Vec<Uuid>, Vec<&str>) = items.into_iter().unzip();
    // A state that a crash loses is only looked up again.
    let mut tx = crate::db::begin_unsynced(pool).await?;
    sqlx::query(
        "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
         SELECT 'check',$1,e.id,i.state,now()+make_interval(secs=>$4),$4
         FROM unnest($2::uuid[],$3::text[]) i(id,state) JOIN entities e ON e.id=i.id
         ON CONFLICT(step,entity_id) WHERE family='check' DO UPDATE
         SET input_state=excluded.input_state,due_at=excluded.due_at,waited=excluded.waited",
    )
    .bind(job)
    .bind(ids)
    .bind(states)
    .bind(wait.as_secs() as i64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
