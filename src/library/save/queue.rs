//! Saves beside the media by itself, for the libraries whose settings ask for
//! it. One job looks at one movie, series or artist.
use std::{collections::HashSet, path::PathBuf, time::Duration};

use anyhow::Result;
use riverqueue::{
    Client, InsertOpts, Job, JobArgs, WorkContext, WorkOutcome, Worker, WorkerTimeout,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{Action, Side, Step, Wanted, plan, sides};
use crate::library::volume::{
    self,
    write::{self, Mark},
};

pub(crate) const QUEUE: &str = "beside";
/// Jobs that wait at the same time. The next look adds more.
const WAITING: i64 = 200;

#[derive(Clone, Debug, Serialize, Deserialize, JobArgs)]
#[river(kind = "save_beside")]
pub(crate) struct Save {
    library_id: Uuid,
    item_id: Uuid,
}

pub(crate) struct Saver(pub PgPool);

/// Look at the title of this item at once. For edits, which should not wait
/// until the next day.
pub(crate) async fn look_again(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM saved_titles WHERE entity_id IN (
             SELECT coalesce(p.parent_id,e.parent_id,e.id) FROM entities e
             LEFT JOIN entities p ON p.id=e.parent_id WHERE e.id=$1)",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The settings of a library. Both are off unless turned on.
async fn wanted(pool: &PgPool, library: Uuid) -> sqlx::Result<Wanted> {
    let (pictures, nfo) = sqlx::query_as(
        "SELECT coalesce(bool_or(c.key='save_pictures'),false),coalesce(bool_or(c.key='save_nfo'),false)
         FROM libraries_config c JOIN libraries l ON l.id=c.library_id AND l.removed_at IS NULL
         WHERE c.library_id=$1 AND c.library_path_id IS NULL AND c.value='true'
           AND c.key IN ('save_pictures','save_nfo')",
    )
    .bind(library)
    .fetch_one(pool)
    .await?;
    Ok(Wanted {
        pictures,
        nfo,
        write: true,
    })
}

/// Queue the titles that are due: never looked at, changed since, or not looked
/// at for a month. Each at most once a day, which is also how often Heya adds to
/// a file that another program keeps rewriting.
async fn fill(pool: &PgPool, client: &Client) -> Result<()> {
    let due: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "WITH asked AS MATERIALIZED (
             SELECT DISTINCT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
             WHERE l.removed_at IS NULL AND c.library_path_id IS NULL AND c.value='true'
               AND c.key IN ('save_pictures','save_nfo')
         ), room AS MATERIALIZED (
             SELECT greatest(0,$2-count(*)) AS n FROM river_job
             WHERE queue=$1 AND state IN ('available','running','scheduled','retryable','pending')
         ), due AS (
             SELECT e.library_id,e.id FROM entities e
             WHERE e.library_id IN (SELECT id FROM asked) AND e.parent_id IS NULL AND e.available
               AND NOT EXISTS (SELECT FROM saved_titles t WHERE t.entity_id=e.id)
             UNION
             SELECT c.library_id,coalesce(p.parent_id,c.parent_id,c.id) FROM entities c
             LEFT JOIN entities p ON p.id=c.parent_id
             JOIN saved_titles t ON t.entity_id=coalesce(p.parent_id,c.parent_id,c.id)
             WHERE c.library_id IN (SELECT id FROM asked) AND c.available
               AND c.changed_at>now()-interval '3 days'
               AND c.changed_at>t.looked_at AND t.looked_at<now()-interval '1 day'
             UNION
             SELECT e.library_id,e.id FROM saved_titles t JOIN entities e ON e.id=t.entity_id
             WHERE t.looked_at<now()-interval '30 days' AND e.available
               AND e.library_id IN (SELECT id FROM asked)
         )
         SELECT d.library_id,d.id FROM due d
         WHERE NOT EXISTS (SELECT FROM river_job j WHERE j.kind='save_beside'
               AND j.state IN ('available','running','scheduled','retryable','pending')
               AND j.args @> jsonb_build_object('item_id',d.id))
         ORDER BY d.id LIMIT (SELECT n FROM room)",
    )
    .bind(QUEUE)
    .bind(WAITING)
    .fetch_all(pool)
    .await?;
    if due.is_empty() {
        return Ok(());
    }
    let jobs = due.into_iter().map(|(library_id, item_id)| {
        (
            Save {
                library_id,
                item_id,
            },
            InsertOpts::default()
                .with_queue(QUEUE)
                .with_max_attempts(3)
                .with_priority(4),
        )
    });
    client.insert_many(jobs).await?;
    Ok(())
}

pub(crate) async fn maintain(pool: &PgPool) -> Result<()> {
    if crate::runtime::keeps_files().is_err() {
        return std::future::pending().await;
    }
    let client = Client::builder(pool.clone()).build()?;
    let mut timer = tokio::time::interval(Duration::from_secs(60));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if let Err(error) = fill(pool, &client).await {
            tracing::warn!(%error, "could not queue files to save beside the media");
        }
    }
}

/// The path without the ending that a file beside one video has, such as
/// `-thumb.jpg`. `None` for the files of a whole folder.
fn video(kind: &str, path: &str) -> Option<String> {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = match kind {
        // `Film.trickplay/320 - 10x10/0.jpg`
        "trickplay" => return path.rsplit_once(".trickplay/").map(|(stem, _)| stem.into()),
        "nfo" => match name {
            "movie.nfo" | "tvshow.nfo" | "season.nfo" | "artist.nfo" | "album.nfo" => return None,
            _ => name.strip_suffix(".nfo")?,
        },
        _ if name.starts_with("season") => return None,
        _ => name.rsplit_once('.')?.0.rsplit_once('-')?.0,
    };
    Some(if folder.is_empty() {
        stem.into()
    } else {
        format!("{folder}/{stem}")
    })
}

/// Row, library folder, path, kind, title, size and hash of a saved file.
type Saved = (Uuid, Uuid, String, String, Uuid, i64, Vec<u8>);

/// Take away our files whose media went elsewhere, once the same file lies
/// beside the media at its new place. A file that somebody changed stays.
async fn follow(
    pool: &PgPool,
    sides: &std::collections::HashMap<Uuid, Side>,
    id: Uuid,
    steps: &[Step],
) -> Result<usize> {
    let planned: HashSet<&str> = steps.iter().map(|step| &step.path[..]).collect();
    let settled: HashSet<(Uuid, &str)> = steps
        .iter()
        .filter(|step| step.written || step.action == Action::Nothing)
        .map(|step| (step.entity_id, step.kind))
        .collect();
    let old: Vec<Saved> = sqlx::query_as(
        "SELECT s.id,s.library_path_id,s.path,s.kind,s.entity_id,s.size_bytes,s.sha256 FROM saved_files s
         JOIN entities e ON e.id=s.entity_id LEFT JOIN entities p ON p.id=e.parent_id
         WHERE coalesce(p.parent_id,e.parent_id,e.id)=$1 AND s.original_sha256 IS NULL
           AND s.finished_at IS NOT NULL",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let mut gone = 0;
    for (row, path_id, path, kind, entity, size, hash) in old {
        if planned.contains(&path[..]) || !settled.contains(&(entity, &kind[..])) {
            continue;
        }
        let Some(Side::Folder(root)) = sides.get(&path_id) else {
            continue;
        };
        let video = video(&kind, &path);
        let place = match &video {
            Some(stem) => format!("{stem}."),
            None => match path.rsplit_once('/') {
                Some((folder, _)) => format!("{folder}/"),
                None => continue,
            },
        };
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM library_files WHERE library_path_id=$1
                 AND class='primary' AND status<>'missing' AND starts_with(path,$2))",
        )
        .bind(path_id)
        .bind(&place)
        .fetch_one(pool)
        .await?;
        let Ok(sha256) = <[u8; 32]>::try_from(hash) else {
            continue;
        };
        if used {
            continue;
        }
        let known = Mark {
            size: size as u64,
            sha256,
        };
        let (root, file) = (root.clone(), PathBuf::from(&path));
        let taken = tokio::task::spawn_blocking(move || -> Result<bool> {
            let taken = write::remove(&root, &file, known)?;
            // The folders of the sheets are ours too, when nothing else is there.
            if taken && file.to_string_lossy().contains(".trickplay/") {
                for folder in file.ancestors().skip(1).take(2) {
                    if !write::remove_folder(&root, folder)? {
                        break;
                    }
                }
            }
            Ok(taken)
        })
        .await?;
        match taken {
            Ok(taken) => {
                gone += usize::from(taken);
                // Gone already, or taken now: Heya keeps no file there.
                sqlx::query("DELETE FROM saved_files WHERE id=$1")
                    .bind(row)
                    .execute(pool)
                    .await?;
            }
            Err(error) => tracing::info!(%error, "a saved file stays at the old place"),
        }
    }
    Ok(gone)
}

async fn save(pool: &PgPool, args: &Save) -> Result<serde_json::Value> {
    let wanted = wanted(pool, args.library_id).await?;
    let mut notes = Vec::new();
    if !wanted.pictures && !wanted.nfo {
        return Ok(serde_json::json!({"written":0}));
    }
    let started: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT now()").fetch_one(pool).await?;
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entities WHERE id=$1 AND library_id=$2 AND available)",
    )
    .bind(args.item_id)
    .bind(args.library_id)
    .fetch_one(pool)
    .await?;
    if !live {
        return Ok(serde_json::json!({"written":0}));
    }
    let sides = sides(pool, args.library_id, true, &mut notes).await?;
    let (steps, refused) = plan(pool, &sides, args.library_id, args.item_id, wanted).await?;
    let failed = steps
        .iter()
        .filter(|step| !step.written && step.bytes > 0)
        .count();
    let taken = if failed == 0 && !sides.is_empty() {
        follow(pool, &sides, args.item_id, &steps).await?
    } else {
        0
    };
    sqlx::query(
        "INSERT INTO saved_titles(entity_id,looked_at) VALUES($1,$2)
         ON CONFLICT (entity_id) DO UPDATE SET looked_at=excluded.looked_at",
    )
    .bind(args.item_id)
    .bind(started)
    .execute(pool)
    .await?;
    let written = steps.iter().filter(|step| step.written).count();
    let left = steps
        .iter()
        .filter(|step| step.action == Action::Leave)
        .count()
        + refused.len();
    Ok(serde_json::json!({
        "written":written,"failed":failed,"left":left,"removed":taken,"folders_closed":notes.len(),
    }))
}

impl Worker<Save> for Saver {
    type Error = anyhow::Error;

    fn timeout(&self, _: &Job<Save>) -> WorkerTimeout {
        crate::jobs::settings::timeout("save_beside")
    }

    async fn work(&self, ctx: WorkContext, job: Job<Save>) -> Result<WorkOutcome> {
        if let Some(wait) =
            crate::scheduler::window::hold(&self.0, Some(&job.row.queue), job.id()).await?
        {
            return Ok(WorkOutcome::Snooze(wait));
        }
        // Stopped in the middle, a file is finished or as it was before.
        let outcome = tokio::select! {
            _ = ctx.cancellation_token().cancelled() => return Err(crate::library::interrupted()),
            outcome = save(&self.0, &job.args) => outcome,
        };
        match outcome {
            Ok(done) => {
                ctx.record_output(&done)?;
                Ok(WorkOutcome::Complete)
            }
            // Storage that went away is no failed attempt.
            Err(error) if volume::unreachable(&error) => {
                Ok(WorkOutcome::Snooze(Duration::from_secs(300)))
            }
            Err(error) => {
                tracing::warn!(item_id=%job.args.item_id, "could not save beside the media: {}",
                    crate::jobs::media::cause(&error));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::video;

    #[test]
    fn a_saved_file_knows_its_video() {
        for (kind, path, stem) in [
            (
                "nfo",
                "Show/S1/Show - S01E01 [x].nfo",
                Some("Show/S1/Show - S01E01 [x]"),
            ),
            ("nfo", "Show/tvshow.nfo", None),
            (
                "picture",
                "Show/S1/Show - S01E01-thumb.jpg",
                Some("Show/S1/Show - S01E01"),
            ),
            ("picture", "Show/season01-poster.jpg", None),
            ("picture", "Show/poster.jpg", None),
            (
                "trickplay",
                "Film/Film.trickplay/320 - 10x10/0.jpg",
                Some("Film/Film"),
            ),
        ] {
            assert_eq!(video(kind, path).as_deref(), stem, "{path}");
        }
    }
}
