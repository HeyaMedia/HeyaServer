//! Tell a client that a playback of its sign-in ended without its doing.
//!
//! Many places can delete a playback, also the command line and the database
//! itself. A right to the file can go as well. So each socket compares the playbacks that this server holds for its
//! sign-in with the saved ones, beside its other samples.
use std::collections::{HashMap, HashSet};

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    Timestamp,
    http::playback::{Ended, open_playbacks, why_ended},
};

#[derive(Default)]
pub(super) struct Playbacks {
    /// The open ones at the last look, with their ends.
    open: HashMap<Uuid, Timestamp>,
    /// Without a saved row at the last look. One is told of when the row is
    /// still missing at the next: a new or closing playback has a moment
    /// between the two.
    missing: HashSet<Uuid>,
    told: HashSet<Uuid>,
}

impl Playbacks {
    /// The playbacks that ended since the last look.
    pub async fn ended(
        &mut self,
        conn: &mut PgConnection,
        session: Uuid,
    ) -> sqlx::Result<Vec<(Uuid, Ended)>> {
        let open = open_playbacks(session);
        if open.is_empty() && self.open.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = open.keys().copied().collect();
        let saved: Vec<Uuid> = if ids.is_empty() {
            Vec::new()
        } else {
            // One whose file the account may no longer open is as good as gone.
            sqlx::query_scalar(
                "SELECT p.id FROM playback_sessions p JOIN accounts a ON a.id=p.account_id
                 JOIN library_files f ON f.id=p.file_id
                 JOIN library_paths root ON root.id=f.library_path_id
                 JOIN libraries l ON l.id=root.library_id AND l.removed_at IS NULL
                 JOIN library_access g ON g.library_id=l.id AND g.account_id=a.id
                 WHERE p.id=ANY($1) AND (a.max_age IS NULL OR age_allows_file(a.id,f.id))",
            )
            .bind(ids)
            .fetch_all(conn)
            .await?
        };
        Ok(self.compare(open, &saved, why_ended, chrono::Utc::now()))
    }

    /// The sign-in is over, and all of its playbacks with it.
    pub fn all(&mut self) -> Vec<Uuid> {
        let told = std::mem::take(&mut self.told);
        std::mem::take(&mut self.open)
            .into_keys()
            .filter(|id| !told.contains(id))
            .collect()
    }

    fn compare(
        &mut self,
        open: HashMap<Uuid, Timestamp>,
        saved: &[Uuid],
        why: impl Fn(Uuid) -> Option<Ended>,
        now: Timestamp,
    ) -> Vec<(Uuid, Ended)> {
        let mut ended = Vec::new();
        for (id, expires) in &self.open {
            if open.contains_key(id) || self.told.contains(id) {
                continue;
            }
            // Without a reason the client closed or replaced it.
            if let Some(why) = why(*id).or((*expires <= now).then_some(Ended::Expired)) {
                ended.push((*id, why));
            }
        }
        let missing: HashSet<Uuid> = open
            .keys()
            .copied()
            .filter(|id| !saved.contains(id))
            .collect();
        for id in missing.intersection(&self.missing) {
            if self.told.insert(*id) {
                ended.push((*id, why(*id).unwrap_or(Ended::Revoked)));
            }
        }
        self.told.retain(|id| open.contains_key(id));
        self.missing = missing;
        self.open = open;
        ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_is_told_once_and_not_when_the_client_made_it() {
        let now = chrono::Utc::now();
        let later = now + chrono::TimeDelta::hours(1);
        let [stopped, closed, expired, revoked] = [(); 4].map(|()| Uuid::now_v7());
        let why = |id| (id == stopped).then_some(Ended::Stopped);
        let mut seen = Playbacks::default();
        let all = HashMap::from([
            (stopped, later),
            (closed, later),
            (expired, now),
            (revoked, later),
        ]);
        let saved = [stopped, closed, expired, revoked];
        assert!(seen.compare(all, &saved, why, now).is_empty());

        // Three are gone. The row of the fourth is missing for the first time.
        let left = HashMap::from([(revoked, later)]);
        let mut ended = seen.compare(left.clone(), &[], why, now);
        ended.sort_by_key(|(id, _)| *id);
        assert_eq!(
            ended,
            [(stopped, Ended::Stopped), (expired, Ended::Expired)]
        );
        let ended = seen.compare(left.clone(), &[], why, now);
        assert_eq!(ended, [(revoked, Ended::Revoked)]);
        assert!(seen.compare(left, &[], why, now).is_empty());
        assert!(seen.all().is_empty());

        // A row that comes a moment later is no end.
        let new = HashMap::from([(closed, later)]);
        assert!(seen.compare(new.clone(), &[], why, now).is_empty());
        assert!(seen.compare(new.clone(), &[closed], why, now).is_empty());
        assert!(seen.compare(new, &[], why, now).is_empty());
        assert_eq!(seen.all(), [closed]);
    }
}
