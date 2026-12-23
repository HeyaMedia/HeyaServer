//! The rows of a check that reads a whole library, kept between its rounds.
//!
//! A round reads again only the groups, artists or albums, whose entities have
//! a new `changed_at`: a scan that publishes files, a record that is published
//! or cleared, an edit by an administrator. Some changes leave `changed_at`
//! alone, such as a lookup that ends without a record or a library whose
//! lookups are switched off, so every [`FULL`] all rows are read again. A
//! check therefore reads a group once more, on its own, before it changes
//! anything, and leaves a group that no longer looks the same.

use crate::Timestamp;
use heya_metadata_client::Uuid;
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const FULL: Duration = Duration::from_secs(10 * 60);

/// What one round reads.
pub(super) struct Scope {
    /// None for all groups.
    pub(super) only: Option<Vec<Uuid>>,
    since: Timestamp,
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
    full: Option<Instant>,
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
    pub(super) async fn scope(&self, pool: &PgPool, changed: &'static str) -> sqlx::Result<Scope> {
        // `changed_at` is when a transaction began, and it can commit a while
        // later, so each round looks back past the one before.
        let since: Timestamp = sqlx::query_scalar("SELECT clock_timestamp()-interval '2 minutes'")
            .fetch_one(pool)
            .await?;
        let only = match (self.since, self.full) {
            (Some(last), Some(full)) if full.elapsed() < FULL => Some(
                sqlx::query_scalar(changed)
                    .bind(last)
                    .fetch_all(pool)
                    .await?,
            ),
            _ => None,
        };
        Ok(Scope { only, since })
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
            None => {
                self.rows.clear();
                self.full = Some(Instant::now());
            }
        }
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
