//! The rows of a check that reads a whole library, kept between its rounds.
//!
//! A round reads again only the groups, artists or albums, whose entities have
//! a new `changed_at`: a scan that publishes files, a record that is published
//! or cleared, an edit by an administrator. Some changes leave `changed_at`
//! alone, such as a lookup that ends without a record, so once every [`FULL`]
//! all rows are read again. A check therefore reads a group once more, on its
//! own, before it changes anything, and leaves a group that no longer looks
//! the same.
//!
//! The mark is in `background_rounds`, and the groups that still wait for
//! their check are in the check rows in `steps`. A start reads those and what
//! changed, not everything.

use crate::{Timestamp, rounds};
use heya_metadata_client::Uuid;
use sqlx::PgPool;
use std::{collections::BTreeMap, time::Duration};

const FULL: Duration = Duration::from_secs(24 * 60 * 60);

/// What one round reads.
pub(super) struct Scope {
    /// None for all groups.
    pub(super) only: Option<Vec<Uuid>>,
    since: Timestamp,
    /// When all groups were last read.
    full: Timestamp,
}

/// Artists of the music libraries whose own entry or one of whose albums
/// changed since `$1`.
pub(super) const ARTISTS: &str =
    "SELECT DISTINCT CASE WHEN e.kind='album' THEN e.parent_id ELSE e.id END
     FROM libraries l JOIN entities e ON e.library_id=l.id AND e.changed_at>=$1
     WHERE l.removed_at IS NULL AND l.kind='music' AND e.kind IN ('artist','album')";

/// Albums of the music libraries that changed since `$1`, or one of whose songs
/// did.
pub(super) const ALBUMS: &str =
    "SELECT DISTINCT CASE WHEN e.kind='track' THEN e.parent_id ELSE e.id END
     FROM libraries l JOIN entities e ON e.library_id=l.id AND e.changed_at>=$1
     WHERE l.removed_at IS NULL AND l.kind='music' AND e.kind IN ('album','track')
       AND (e.kind='album' OR e.parent_id IS NOT NULL)";

pub(super) struct Kept<T> {
    rows: BTreeMap<Uuid, Vec<T>>,
    since: Option<Timestamp>,
    full: Option<Timestamp>,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            rows: BTreeMap::new(),
            since: None,
            full: None,
        }
    }
}

impl<T: Clone> Kept<T> {
    /// What to read now. `changed` is [`ARTISTS`] or [`ALBUMS`].
    pub(super) async fn scope(
        &self,
        pool: &PgPool,
        job: &str,
        changed: &'static str,
    ) -> sqlx::Result<Scope> {
        let now = rounds::horizon(pool).await?;
        let mark = match (self.since, self.full) {
            (Some(since), Some(full)) => Some((since, full)),
            _ => sqlx::query_as(
                "SELECT marked_at,sweep_started_at FROM passes WHERE pass_type='round' AND job=$1",
            )
            .bind(job)
            .fetch_optional(pool)
            .await?,
        };
        let fresh = |full: Timestamp| (now - full).to_std().is_ok_and(|age| age < FULL);
        let Some((last, full)) = mark.filter(|(_, full)| fresh(*full)) else {
            return Ok(Scope {
                only: None,
                since: now,
                full: now,
            });
        };
        let mut only: Vec<Uuid> = sqlx::query_scalar(changed)
            .bind(last - chrono::Duration::minutes(1))
            .fetch_all(pool)
            .await?;
        // After a start nothing is kept yet, so read what still waits too.
        if self.since.is_none() {
            let open: Vec<Uuid> =
                sqlx::query_scalar("SELECT entity_id FROM steps WHERE family='check' AND step=$1")
                    .bind(job)
                    .fetch_all(pool)
                    .await?;
            only.extend(open);
            only.sort_unstable();
            only.dedup();
        }
        Ok(Scope {
            only: Some(only),
            since: now,
            full,
        })
    }

    /// Save the mark of this round and the groups that still wait, which a
    /// start reads again. A group that did not wait before is due at once.
    pub(super) async fn keep(&self, pool: &PgPool, job: &str, open: &[Uuid]) -> sqlx::Result<()> {
        let mut tx = crate::db::begin_unsynced(pool).await?;
        sqlx::query(
            "DELETE FROM steps
             WHERE family='check' AND step=$1 AND entity_id NOT IN (SELECT unnest($2::uuid[]))",
        )
        .bind(job)
        .bind(open)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO steps(family,step,entity_id,input_state,due_at,waited)
             SELECT 'check',$1,e.id,'','epoch',0 FROM entities e
             WHERE e.id IN (SELECT unnest($2::uuid[]))
             ON CONFLICT(step,entity_id) WHERE family='check' DO NOTHING",
        )
        .bind(job)
        .bind(open)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO passes(pass_type,changes,job,marked_at,sweep_started_at)
             VALUES('round',0,$1,$2,$3) ON CONFLICT(job) WHERE pass_type='round' DO UPDATE
             SET marked_at=excluded.marked_at,sweep_started_at=excluded.sweep_started_at",
        )
        .bind(job)
        .bind(self.since)
        .bind(self.full)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    /// Take in what was read for this scope, in order within each group, and
    /// return all rows, ordered by group.
    pub(super) fn update(
        &mut self,
        scope: Scope,
        rows: Vec<T>,
        group: impl Fn(&T) -> Uuid,
    ) -> Vec<T> {
        match &scope.only {
            Some(only) => {
                for id in only {
                    self.rows.remove(id);
                }
            }
            None => self.rows.clear(),
        }
        self.full = Some(scope.full);
        self.since = Some(scope.since);
        for row in rows {
            self.rows.entry(group(&row)).or_default().push(row);
        }
        self.rows.values().flatten().cloned().collect()
    }

    /// Keep the rows of one group as they were read just now.
    pub(super) fn replace(&mut self, id: Uuid, rows: Vec<T>) {
        if rows.is_empty() {
            self.rows.remove(&id);
        } else {
            self.rows.insert(id, rows);
        }
    }
}
