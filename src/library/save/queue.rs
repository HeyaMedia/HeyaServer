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
/// What is due and does not wait already.
macro_rules! queued {
    () => {
        "SELECT d.library_id,d.id FROM due d
         WHERE d.id::text NOT IN (SELECT j.args->>'item_id' FROM river_job j
             WHERE j.queue=$3 AND j.kind='save_beside' AND j.args->>'item_id' IS NOT NULL
               AND j.state IN ('available','running','scheduled','retryable','pending'))
         ORDER BY d.id LIMIT $2"
    };
}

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

/// Look at the titles of this video at once, as its pictures are ready now.
pub(crate) async fn look_again_at_file(pool: &PgPool, file: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM saved_titles WHERE entity_id IN (
             SELECT coalesce(p.parent_id,e.parent_id,e.id) FROM entity_files x
             JOIN entities e ON e.id=x.entity_id
             LEFT JOIN entities p ON p.id=e.parent_id WHERE x.file_id=$1)",
    )
    .bind(file)
    .execute(pool)
    .await?;
    Ok(())
}

/// Queue the titles that are due: never looked at, or, with `all`, also those
/// that changed since or were not looked at for a month. A change counts at most
/// once a day, which is also how often Heya adds to a file that another program
/// keeps rewriting.
async fn fill(pool: &PgPool, client: &Client, all: bool) -> Result<()> {
    let asked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
         WHERE l.removed_at IS NULL AND c.library_path_id IS NULL AND c.value='true'
           AND c.key IN ('save_pictures','save_nfo')",
    )
    .fetch_all(pool)
    .await?;
    if asked.is_empty() {
        return Ok(());
    }
    let room: i64 = sqlx::query_scalar(
        "SELECT greatest(0,$2-count(*)) FROM river_job
         WHERE queue=$1 AND state IN ('available','running','scheduled','retryable','pending')",
    )
    .bind(QUEUE)
    .bind(WAITING)
    .fetch_one(pool)
    .await?;
    if room == 0 {
        return Ok(());
    }
    let query = if all {
        concat!(
            "WITH due AS (
                 SELECT e.library_id,e.id FROM entities e
                 WHERE e.library_id=ANY($1) AND e.parent_id IS NULL AND e.available
                   AND NOT EXISTS (SELECT FROM saved_titles t WHERE t.entity_id=e.id)
                 UNION
                 SELECT c.library_id,coalesce(p.parent_id,c.parent_id,c.id) FROM entities c
                 LEFT JOIN entities p ON p.id=c.parent_id
                 JOIN saved_titles t ON t.entity_id=coalesce(p.parent_id,c.parent_id,c.id)
                 WHERE c.library_id=ANY($1) AND c.available
                   AND c.changed_at>now()-interval '3 days'
                   AND c.changed_at>t.looked_at AND t.looked_at<now()-interval '1 day'
                 UNION
                 -- Radarr writes its files anew each day, without what Heya added.
                 SELECT e.library_id,t.entity_id FROM saved_files s
                 JOIN library_files f ON f.library_path_id=s.library_path_id AND f.path=s.path
                   AND f.status<>'missing' AND f.size_bytes<>s.size_bytes
                 JOIN entities e ON e.id=s.entity_id LEFT JOIN entities p ON p.id=e.parent_id
                 JOIN saved_titles t ON t.entity_id=coalesce(p.parent_id,e.parent_id,e.id)
                 WHERE s.original_sha256 IS NOT NULL AND s.finished_at IS NOT NULL
                   AND e.library_id=ANY($1) AND t.looked_at<now()-interval '1 day'
                 UNION
                 SELECT e.library_id,e.id FROM saved_titles t JOIN entities e ON e.id=t.entity_id
                 WHERE t.looked_at<now()-interval '30 days' AND e.available
                   AND e.library_id=ANY($1)) ",
            queued!()
        )
    } else {
        concat!(
            "WITH due AS (
                 SELECT e.library_id,e.id FROM entities e
                 WHERE e.library_id=ANY($1) AND e.parent_id IS NULL AND e.available
                   AND NOT EXISTS (SELECT FROM saved_titles t WHERE t.entity_id=e.id)) ",
            queued!()
        )
    };
    let due: Vec<(Uuid, Uuid)> = sqlx::query_as(query)
        .bind(asked)
        .bind(room)
        .bind(QUEUE)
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
    let mut minute = 0_u64;
    loop {
        timer.tick().await;
        // What changed takes a longer look over the libraries.
        if let Err(error) = fill(pool, &client, minute.is_multiple_of(60)).await {
            tracing::warn!(%error, "could not queue files to save beside the media");
        }
        if minute.is_multiple_of(10)
            && let Err(error) = crate::library::trash::settle(pool).await
        {
            tracing::warn!(%error, "could not finish a removal that was cut off");
        }
        minute += 1;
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

/// What a saved file is for its title, whatever the video is called: its name
/// without the ending, or what follows the name of the video.
fn part<'a>(kind: &str, path: &'a str) -> &'a str {
    if kind == "nfo" {
        return "";
    }
    let rest = match video(kind, path) {
        Some(stem) => &path[stem.len()..],
        None => path.rsplit('/').next().unwrap_or(path),
    };
    rest.rsplit_once('.').map_or(rest, |(rest, _)| rest)
}

/// Let the sheets of a video that got another name go along with it. It is the
/// same video, so there is no need to draw them again.
async fn move_sheets(
    pool: &PgPool,
    sides: &std::collections::HashMap<Uuid, Side>,
    id: Uuid,
) -> Result<()> {
    let rows: Vec<(Uuid, Uuid, String, i64, Vec<u8>, String)> = sqlx::query_as(concat!(
        parts!(),
        "SELECT s.id,s.library_path_id,s.path,s.size_bytes,s.sha256,f.path FROM parts
         JOIN saved_files s ON s.entity_id=parts.id
         JOIN library_files f ON f.id=s.file_id AND f.library_path_id=s.library_path_id
           AND f.status<>'missing'
         WHERE s.kind='trickplay' AND s.finished_at IS NOT NULL ORDER BY s.path",
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    for (row, path_id, path, size, hash, now) in rows {
        let Some((old, place)) = path.rsplit_once(".trickplay/") else {
            continue;
        };
        let stem = now.rsplit_once('.').map_or(&now[..], |(stem, _)| stem);
        let (Some(Side::Folder(root)), Ok(sha256)) =
            (sides.get(&path_id), <[u8; 32]>::try_from(hash))
        else {
            continue;
        };
        if old == stem {
            continue;
        }
        let known = Mark {
            size: size as u64,
            sha256,
        };
        let to = format!("{stem}.trickplay/{place}");
        let (root, from, target) = (root.clone(), PathBuf::from(&path), PathBuf::from(&to));
        let home = PathBuf::from(super::parent(&now));
        let moved = tokio::task::spawn_blocking(move || -> Result<bool> {
            let moved = write::rename(&root, &from, &home, &target, known)?;
            if moved {
                emptied(&root, &from)?;
            }
            Ok(moved)
        })
        .await?;
        match moved {
            Ok(true) => {
                let mut tx = crate::db::begin_kept(pool).await?;
                sqlx::query("UPDATE saved_files SET path=$2 WHERE id=$1")
                    .bind(row)
                    .bind(&to)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            Ok(false) => {}
            Err(error) => tracing::info!(%error, "seek-bar pictures stay at the old place"),
        }
    }
    Ok(())
}

/// Remove the folders of a set of sheets, when nothing is left in them.
fn emptied(root: &std::path::Path, sheet: &std::path::Path) -> Result<()> {
    for folder in sheet.ancestors().skip(1).take(2) {
        if !write::remove_folder(root, folder)? {
            break;
        }
    }
    Ok(())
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
    // A picture of somebody else is no reason to take ours away.
    let settled: HashSet<(Uuid, &str, &str)> = steps
        .iter()
        .filter(|step| step.written || step.action == Action::Nothing && step.reason.is_none())
        .map(|step| (step.entity_id, step.kind, part(step.kind, &step.path)))
        .collect();
    let old: Vec<Saved> = sqlx::query_as(concat!(
        parts!(),
        "SELECT s.id,s.library_path_id,s.path,s.kind,s.entity_id,s.size_bytes,s.sha256
         FROM parts JOIN saved_files s ON s.entity_id=parts.id
         WHERE s.original_sha256 IS NULL AND s.finished_at IS NOT NULL",
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    let mut gone = 0;
    for (row, path_id, path, kind, entity, size, hash) in old {
        if planned.contains(&path[..])
            || !settled.contains(&(entity, &kind[..], part(&kind, &path)))
        {
            continue;
        }
        let Some(Side::Folder(root)) = sides.get(&path_id) else {
            continue;
        };
        let video = video(&kind, &path);
        // The next character closes the range of the index.
        let (from, to) = match &video {
            Some(stem) => (format!("{stem}."), format!("{stem}/")),
            None => match path.rsplit_once('/') {
                Some((folder, _)) => (format!("{folder}/"), format!("{folder}0")),
                None => continue,
            },
        };
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM library_files WHERE library_path_id=$1
                 AND class='primary' AND status<>'missing' AND path>=$2 AND path<$3)",
        )
        .bind(path_id)
        .bind(&from)
        .bind(&to)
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
                emptied(&root, &file)?;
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
    if wanted.pictures {
        move_sheets(pool, &sides, args.item_id).await?;
    }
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
    // An original that is still to come is worth a look tomorrow.
    let waits = steps
        .iter()
        .any(|step| step.reason.as_deref() == Some(super::NOT_STORED));
    let looked = if waits {
        started - chrono::Duration::days(29)
    } else {
        started
    };
    // An edit or new seek-bar pictures may have come after they were read here.
    // Without a row the title is looked at again within a minute.
    let stale: bool = sqlx::query_scalar(concat!(
        parts!(),
        "SELECT EXISTS(SELECT FROM parts WHERE changed_at>=$2)
             OR EXISTS(SELECT FROM parts JOIN entity_files x ON x.entity_id=parts.id
                 JOIN video_made m ON m.file_id=x.file_id AND m.kind='trickplay'
                 WHERE m.outcome='made' AND m.at>=$2)",
    ))
    .bind(args.item_id)
    .bind(started)
    .fetch_one(pool)
    .await?;
    let note = if stale {
        sqlx::query("DELETE FROM saved_titles WHERE entity_id=$1").bind(args.item_id)
    } else {
        sqlx::query(
            "INSERT INTO saved_titles(entity_id,looked_at) VALUES($1,$2)
             ON CONFLICT (entity_id) DO UPDATE SET looked_at=excluded.looked_at",
        )
        .bind(args.item_id)
        .bind(looked)
    };
    note.execute(pool).await?;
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
            outcome = crate::background::job(crate::library::volume::pulse::guarded(save(&self.0, &job.args))) => outcome,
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
    use super::{part, video};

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
        assert_eq!(part("picture", "Show/S1/A-thumb.jpg"), "-thumb");
        assert_eq!(
            part("picture", "Show/poster.webp"),
            part("picture", "Film/poster.jpg")
        );
        assert_ne!(
            part("picture", "Show/poster.jpg"),
            part("picture", "Show/logo.png")
        );
    }
}
